use rayon::prelude::*;
use regex::Regex;
use reqwest::blocking::Client;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::OnceLock;

use crate::config::FeludaConfig;
use crate::debug::{log, log_debug, log_error, LogLevel};
use crate::licenses::{
    detect_license_from_content, detect_license_in_dir, fetch_licenses_from_github,
    is_license_restrictive, LicenseCompatibility, LicenseInfo,
};
use crate::purl::Ecosystem;

#[derive(Debug, Clone)]
pub struct NuGetPackage {
    pub name: String,
    pub version: String,
}

#[derive(Deserialize, Serialize, Debug)]
struct PackagesLockJson {
    version: i32,
    // Ordered maps, so packages come out in the same order on every run.
    dependencies: Option<BTreeMap<String, BTreeMap<String, PackageLockInfo>>>,
}

#[derive(Deserialize, Serialize, Debug)]
struct PackageLockInfo {
    #[serde(rename = "type")]
    package_type: Option<String>,
    resolved: Option<String>,
    #[serde(rename = "contentHash")]
    content_hash: Option<String>,
    dependencies: Option<HashMap<String, String>>,
}

pub fn analyze_dotnet_licenses(project_path: &str, config: &FeludaConfig) -> Vec<LicenseInfo> {
    log(
        LogLevel::Info,
        &format!("Analyzing .NET dependencies from: {project_path}"),
    );

    let known_licenses = match fetch_licenses_from_github() {
        Ok(licenses) => {
            log(
                LogLevel::Info,
                &format!("Fetched {} known licenses from GitHub", licenses.len()),
            );
            licenses
        }
        Err(err) => {
            log_error("Failed to fetch licenses from GitHub", &err);
            HashMap::new()
        }
    };

    let direct_deps = match detect_and_parse_project(project_path) {
        Ok(deps) => deps,
        Err(err) => {
            log_error("Failed to parse .NET project", &err);
            return Vec::new();
        }
    };

    log(
        LogLevel::Info,
        &format!("Found {} direct .NET dependencies", direct_deps.len()),
    );
    log_debug("Direct .NET dependencies", &direct_deps);

    let max_depth = config.dependencies.max_depth;
    log(
        LogLevel::Info,
        &format!("Using max dependency depth: {max_depth}"),
    );

    let all_deps = resolve_dotnet_dependencies(project_path, &direct_deps, max_depth);

    let licenses: Vec<LicenseInfo> = crate::languages::with_lookup_pool(config, || {
        all_deps
            .into_par_iter()
            .map(|(name, version)| {
                log(
                    LogLevel::Info,
                    &format!("Processing dependency: {name} ({version})"),
                );

                let license = Some(fetch_license_for_nuget_package(&name, &version));
                let is_restrictive =
                    is_license_restrictive(&license, &known_licenses, config.strict);

                if is_restrictive {
                    log(
                        LogLevel::Warn,
                        &format!("Restrictive license found: {license:?} for {name}"),
                    );
                }

                LicenseInfo {
                    name,
                    version,
                    license: license.clone(),
                    is_restrictive,
                    compatibility: LicenseCompatibility::Unknown,
                    osi_status: match &license {
                        Some(l) => crate::licenses::get_osi_status(l),
                        None => crate::licenses::OsiStatus::Unknown,
                    },
                    ecosystem: Ecosystem::Nuget,
                    sub_project: None,
                    qualifiers: Default::default(),
                    stated_license: None,
                }
            })
            .collect()
    });

    log(
        LogLevel::Info,
        &format!("Found {} .NET dependencies with licenses", licenses.len()),
    );
    licenses
}

fn detect_and_parse_project(project_path: &str) -> Result<Vec<NuGetPackage>, String> {
    let path = Path::new(project_path);

    if path.extension().and_then(|s| s.to_str()) == Some("slnx") {
        parse_slnx_solution(project_path)
    } else if let Some(ext) = path.extension().and_then(|s| s.to_str()) {
        if ext == "csproj" || ext == "fsproj" || ext == "vbproj" {
            parse_csproj_file(project_path)
        } else {
            Err(format!("Unsupported .NET file type: {ext}"))
        }
    } else {
        let parent_dir = path.parent().unwrap_or(path);
        if let Ok(lock_path) = find_file_in_dir(parent_dir, "packages.lock.json") {
            parse_packages_lock_json(&lock_path)
        } else {
            parse_csproj_file(project_path)
        }
    }
}

fn parse_slnx_solution(slnx_path: &str) -> Result<Vec<NuGetPackage>, String> {
    log(LogLevel::Info, &format!("Parsing .slnx file: {slnx_path}"));

    let content =
        fs::read_to_string(slnx_path).map_err(|e| format!("Failed to read .slnx file: {e}"))?;

    let re = Regex::new(r#"<Project\s+Path="([^"]+)""#)
        .map_err(|e| format!("Failed to compile regex: {e}"))?;

    let slnx_dir = Path::new(slnx_path)
        .parent()
        .ok_or("Failed to get parent directory")?;

    let mut all_packages = Vec::new();
    let mut seen = HashSet::new();

    for cap in re.captures_iter(&content) {
        let project_rel_path = &cap[1];
        let normalized_path = project_rel_path.replace('\\', "/");
        let project_path = slnx_dir.join(normalized_path);

        log(
            LogLevel::Info,
            &format!("Found project in solution: {}", project_path.display()),
        );

        if let Ok(project_path_str) = project_path.to_str().ok_or("Invalid path") {
            match parse_csproj_file(project_path_str) {
                Ok(packages) => {
                    for pkg in packages {
                        let key = format!("{}@{}", pkg.name, pkg.version);
                        if seen.insert(key) {
                            all_packages.push(pkg);
                        }
                    }
                }
                Err(e) => log_error(
                    &format!("Failed to parse project: {}", project_path.display()),
                    &e,
                ),
            }
        }
    }

    log(
        LogLevel::Info,
        &format!("Found {} total packages from solution", all_packages.len()),
    );
    Ok(all_packages)
}

fn parse_csproj_file(csproj_path: &str) -> Result<Vec<NuGetPackage>, String> {
    log(
        LogLevel::Info,
        &format!("Parsing .csproj file: {csproj_path}"),
    );
    crate::unreadable::check(Path::new(csproj_path));
    check_central_packages(Path::new(csproj_path));

    let content =
        fs::read_to_string(csproj_path).map_err(|e| format!("Failed to read .csproj file: {e}"))?;

    let mut packages = Vec::new();

    let pkg_re = Regex::new(r#"<PackageReference\s+Include="([^"]+)"\s+Version="([^"]+)"\s*/?>"#)
        .map_err(|e| format!("Failed to compile regex: {e}"))?;

    for cap in pkg_re.captures_iter(&content) {
        let name = cap[1].to_string();
        let version = cap[2].to_string();
        packages.push(NuGetPackage { name, version });
    }

    let csproj_dir = Path::new(csproj_path)
        .parent()
        .ok_or("Failed to get parent directory")?;

    if let Ok(project_refs) = parse_project_references(&content, csproj_dir) {
        for ref_path in project_refs {
            match parse_csproj_file(&ref_path) {
                Ok(ref_packages) => packages.extend(ref_packages),
                Err(e) => log_error(
                    &format!("Failed to parse project reference: {ref_path}"),
                    &e,
                ),
            }
        }
    }

    log(
        LogLevel::Info,
        &format!("Found {} packages in .csproj", packages.len()),
    );
    Ok(packages)
}

fn check_central_packages(csproj_path: &Path) {
    let resolved = if csproj_path.is_absolute() {
        csproj_path.to_path_buf()
    } else {
        std::env::current_dir()
            .map_or_else(|_| csproj_path.to_path_buf(), |cwd| cwd.join(csproj_path))
    };
    let Some(dir) = resolved.parent() else {
        return;
    };
    for ancestor in dir.ancestors() {
        let candidate = ancestor.join("Directory.Packages.props");
        if candidate.is_file() {
            crate::unreadable::check(&candidate);
            break;
        }
    }
}

fn parse_project_references(content: &str, base_dir: &Path) -> Result<Vec<String>, String> {
    let re = Regex::new(r#"<ProjectReference\s+Include="([^"]+)"\s*/?>"#)
        .map_err(|e| format!("Failed to compile regex: {e}"))?;

    let mut references = Vec::new();
    for cap in re.captures_iter(content) {
        let rel_path = &cap[1];
        let normalized_path = rel_path.replace('\\', "/");
        let abs_path = base_dir.join(normalized_path);
        if let Some(path_str) = abs_path.to_str() {
            references.push(path_str.to_string());
        }
    }

    Ok(references)
}

fn parse_packages_lock_json(lock_path: &str) -> Result<Vec<NuGetPackage>, String> {
    log(
        LogLevel::Info,
        &format!("Parsing packages.lock.json: {lock_path}"),
    );

    let content = fs::read_to_string(lock_path)
        .map_err(|e| format!("Failed to read packages.lock.json: {e}"))?;

    let lock_data: PackagesLockJson = serde_json::from_str(&content)
        .map_err(|e| format!("Failed to parse packages.lock.json: {e}"))?;

    let mut packages = Vec::new();

    if let Some(dependencies) = lock_data.dependencies {
        for (_framework, packages_map) in dependencies {
            for (name, info) in packages_map {
                if let Some(resolved) = &info.resolved {
                    packages.push(NuGetPackage {
                        name: name.clone(),
                        version: resolved.clone(),
                    });
                }
            }
        }
    }

    log(
        LogLevel::Info,
        &format!("Found {} packages in lock file", packages.len()),
    );
    Ok(packages)
}

fn resolve_dotnet_dependencies(
    project_path: &str,
    direct_deps: &[NuGetPackage],
    max_depth: u32,
) -> Vec<(String, String)> {
    if max_depth == 0 {
        return direct_deps
            .iter()
            .map(|p| (p.name.clone(), p.version.clone()))
            .collect();
    }

    match resolve_with_dotnet_list(project_path) {
        Ok(deps) => deps,
        Err(e) => {
            log_error(
                "Failed to resolve with dotnet list, using direct dependencies",
                &e,
            );
            direct_deps
                .iter()
                .map(|p| (p.name.clone(), p.version.clone()))
                .collect()
        }
    }
}

fn resolve_with_dotnet_list(project_path: &str) -> Result<Vec<(String, String)>, String> {
    log(
        LogLevel::Info,
        "Attempting to resolve dependencies with dotnet list package",
    );

    let path = Path::new(project_path);
    let work_dir = if path.is_dir() {
        path
    } else {
        path.parent().ok_or("Failed to get parent directory")?
    };

    let output = crate::command::list(
        "dotnet list package",
        Command::new("dotnet")
            .args(["list", "package", "--include-transitive"])
            .current_dir(work_dir),
    )
    .map_err(|e| format!("Failed to execute dotnet command: {e}"))?;

    if !output.status.success() {
        return Err(format!(
            "dotnet list package failed: {}",
            String::from_utf8_lossy(&output.stderr)
        ));
    }

    let stdout = String::from_utf8_lossy(&output.stdout);
    parse_dotnet_list_output(&stdout)
}

fn parse_dotnet_list_output(output: &str) -> Result<Vec<(String, String)>, String> {
    let re =
        Regex::new(r">\s+(\S+)\s+(\S+)").map_err(|e| format!("Failed to compile regex: {e}"))?;

    // The output repeats a package under every project of a solution and every target
    // framework of a project, so keep each name and version once.
    let mut packages = Vec::new();
    let mut seen = HashSet::new();
    for cap in re.captures_iter(output) {
        let name = cap[1].to_string();
        let version = cap[2].to_string();
        if seen.insert((name.clone(), version.clone())) {
            packages.push((name, version));
        }
    }

    log(
        LogLevel::Info,
        &format!("Parsed {} packages from dotnet list output", packages.len()),
    );
    Ok(packages)
}

pub(crate) fn fetch_license_for_nuget_package(name: &str, version: &str) -> String {
    if let Ok(license) = fetch_from_local_nuget_cache(name, version) {
        return license;
    }

    if let Ok(license) = fetch_from_nuget_api(name, version) {
        return license;
    }

    log(
        LogLevel::Warn,
        &format!("Could not find license for {name} {version}"),
    );
    "Unknown".to_string()
}

fn fetch_from_local_nuget_cache(name: &str, version: &str) -> Result<String, String> {
    let home = std::env::var("HOME")
        .or_else(|_| std::env::var("USERPROFILE"))
        .map_err(|_| "Cannot determine home directory")?;

    let package_dir = PathBuf::from(home)
        .join(".nuget")
        .join("packages")
        .join(name.to_lowercase())
        .join(version);

    let nuspec_path = package_dir.join(format!("{}.nuspec", name.to_lowercase()));
    if nuspec_path.exists() {
        let content =
            fs::read_to_string(&nuspec_path).map_err(|e| format!("Failed to read nuspec: {e}"))?;
        if let Some(license) = resolve_nuspec_license(&content, Some(&package_dir)) {
            return Ok(license);
        }
    }

    // Final local fallback: probe the package dir for a bundled LICENSE/COPYING file.
    detect_license_in_dir(&package_dir).ok_or_else(|| "Not found in local cache".to_string())
}

/// One NuGet client for the process, so lookups reuse its connections.
fn nuget_client() -> Result<&'static Client, String> {
    static CLIENT: OnceLock<Result<Client, String>> = OnceLock::new();
    CLIENT
        .get_or_init(|| {
            crate::http_stats::client_builder()
                .timeout(std::time::Duration::from_secs(10))
                .build()
                .map_err(|e| format!("Failed to create HTTP client: {e}"))
        })
        .as_ref()
        .map_err(Clone::clone)
}

fn fetch_from_nuget_api(name: &str, version: &str) -> Result<String, String> {
    let client = nuget_client()?;

    let nuspec_url = format!(
        "https://api.nuget.org/v3-flatcontainer/{}/{}/{}.nuspec",
        name.to_lowercase(),
        version.to_lowercase(),
        name.to_lowercase()
    );

    log(
        LogLevel::Info,
        &format!("Fetching from NuGet: {nuspec_url}"),
    );

    let response = crate::http_stats::send(&nuspec_url, || client.get(&nuspec_url).send())
        .map_err(|e| format!("Failed to fetch nuspec: {e}"))?;

    if !response.status().is_success() {
        return Err(format!("NuGet API returned status: {}", response.status()));
    }

    let content = response
        .text()
        .map_err(|e| format!("Failed to read response: {e}"))?;

    // No local package dir over the API, so file-type licenses can't be resolved here.
    resolve_nuspec_license(&content, None).ok_or_else(|| "No license found in nuspec".to_string())
}

/// A `<license>` declaration in a nuspec.
enum NuspecLicense {
    /// An SPDX expression (`<license type="expression">` or a recognized `<licenseUrl>`).
    Expression(String),
    /// `<license type="file">` — the value is a path to a bundled license file, relative to
    /// the package root, which must be read and content-detected.
    File(String),
    None,
}

/// Resolve a nuspec's license to a canonical value.
///
/// `package_dir` is the local package root, used to read `type="file"` licenses; pass `None`
/// when parsing a nuspec fetched over the network (file licenses then resolve to `None`).
fn resolve_nuspec_license(content: &str, package_dir: Option<&Path>) -> Option<String> {
    match parse_license_from_nuspec(content) {
        NuspecLicense::Expression(spdx) => Some(spdx),
        NuspecLicense::File(rel) => {
            let dir = package_dir?;
            let text = fs::read_to_string(dir.join(&rel)).ok()?;
            detect_license_from_content(&text)
        }
        NuspecLicense::None => None,
    }
}

fn parse_license_from_nuspec(content: &str) -> NuspecLicense {
    if let Ok(re) = Regex::new(r"<license([^>]*)>([^<]+)</license>") {
        if let Some(cap) = re.captures(content) {
            let attrs = &cap[1];
            let value = cap[2].trim().to_string();
            // `type="file"` means the value is a filename, not an SPDX id.
            if attrs.contains(r#"type="file""#) {
                return NuspecLicense::File(value);
            }
            return NuspecLicense::Expression(value);
        }
    }

    if let Ok(re) = Regex::new(r#"<licenseUrl>([^<]+)</licenseUrl>"#) {
        if let Some(cap) = re.captures(content) {
            let url = cap[1].trim();
            if url.contains("MIT") {
                return NuspecLicense::Expression("MIT".to_string());
            } else if url.contains("Apache") {
                return NuspecLicense::Expression("Apache-2.0".to_string());
            } else if url.contains("BSD") {
                return NuspecLicense::Expression("BSD".to_string());
            } else if url.contains("GPL") {
                return NuspecLicense::Expression("GPL".to_string());
            }
            return NuspecLicense::Expression(url.to_string());
        }
    }

    NuspecLicense::None
}

fn find_file_in_dir(dir: &Path, filename: &str) -> Result<String, String> {
    let file_path = dir.join(filename);
    if file_path.exists() {
        file_path
            .to_str()
            .map(|s| s.to_string())
            .ok_or_else(|| "Invalid path".to_string())
    } else {
        Err(format!("{filename} not found in directory"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    #[test]
    fn test_resolve_nuspec_license_expression() {
        let nuspec =
            r#"<package><metadata><license type="expression">MIT</license></metadata></package>"#;
        assert_eq!(
            resolve_nuspec_license(nuspec, None),
            Some("MIT".to_string())
        );
    }

    #[test]
    fn test_resolve_nuspec_license_file_resolves_from_package_dir() {
        let temp_dir = TempDir::new().unwrap();
        fs::write(
            temp_dir.path().join("LICENSE.txt"),
            "Apache License\nVersion 2.0, January 2004",
        )
        .unwrap();

        // type="file" points at a bundled license; its content is detected, not the filename.
        let nuspec =
            r#"<package><metadata><license type="file">LICENSE.txt</license></metadata></package>"#;
        assert_eq!(
            resolve_nuspec_license(nuspec, Some(temp_dir.path())),
            Some("Apache-2.0".to_string())
        );
    }

    #[test]
    fn test_resolve_nuspec_license_file_without_package_dir() {
        // Over the API we have no package dir, so a file-type license can't be resolved.
        let nuspec =
            r#"<package><metadata><license type="file">LICENSE.txt</license></metadata></package>"#;
        assert_eq!(resolve_nuspec_license(nuspec, None), None);
    }

    #[test]
    fn test_resolve_nuspec_license_url() {
        let nuspec = r#"<package><metadata><licenseUrl>https://opensource.org/licenses/MIT</licenseUrl></metadata></package>"#;
        assert_eq!(
            resolve_nuspec_license(nuspec, None),
            Some("MIT".to_string())
        );
    }

    #[test]
    fn test_parse_dotnet_list_output_keeps_each_package_once() {
        // Two projects of one solution, the first built for two frameworks.
        let output = r#"Project 'RestSharp' has the following package references
   [netstandard2.0]:
   Top-level Package                 Requested   Resolved
   > System.Text.Json                8.0.5       8.0.5

   Transitive Package                Resolved
   > System.Memory                   4.5.5

   [net8.0]:
   Top-level Package                 Requested   Resolved
   > System.Text.Json                8.0.5       8.0.5

Project 'RestSharp.Tests' has the following package references
   [net8.0]:
   Top-level Package                 Requested   Resolved
   > xunit                           2.9.2       2.9.2

   Transitive Package                Resolved
   > System.Memory                   4.5.5
   > System.Text.Json                9.0.0
"#;

        let packages = parse_dotnet_list_output(output).unwrap();

        assert_eq!(
            packages,
            [
                ("System.Text.Json".to_string(), "8.0.5".to_string()),
                ("System.Memory".to_string(), "4.5.5".to_string()),
                ("xunit".to_string(), "2.9.2".to_string()),
                ("System.Text.Json".to_string(), "9.0.0".to_string()),
            ]
        );
    }

    #[test]
    fn test_resolve_nuspec_license_none() {
        assert_eq!(
            resolve_nuspec_license("<package><metadata></metadata></package>", None),
            None
        );
    }
}
