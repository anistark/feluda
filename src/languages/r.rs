use rayon::prelude::*;
use serde_json::Value;
use std::collections::HashMap;
use std::fs;
use std::path::PathBuf;
use std::process::Command;

use crate::config::FeludaConfig;
use crate::debug::{log, log_debug, log_error, LogLevel};
use crate::licenses::{
    detect_license_in_dir, fetch_licenses_from_github, is_license_restrictive, License,
    LicenseCompatibility, LicenseInfo,
};
use crate::purl::Ecosystem;

pub fn analyze_r_licenses(
    package_file_path: &str,
    config: &FeludaConfig,
    no_local: bool,
) -> Vec<LicenseInfo> {
    let mut licenses = Vec::new();
    log(
        LogLevel::Info,
        &format!("Analyzing R dependencies from: {package_file_path}"),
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

    if package_file_path.ends_with("renv.lock") {
        licenses.extend(parse_renv_lock(
            package_file_path,
            &known_licenses,
            config,
            no_local,
        ));
    } else if package_file_path.ends_with("DESCRIPTION") {
        let max_depth = config.dependencies.max_depth;
        licenses.extend(parse_description_file(
            package_file_path,
            max_depth,
            &known_licenses,
            config,
            no_local,
        ));
    } else {
        log(
            LogLevel::Warn,
            &format!("Unsupported R dependency file: {package_file_path}"),
        );
    }

    log(
        LogLevel::Info,
        &format!("Found {} R dependencies with licenses", licenses.len()),
    );
    licenses
}

fn parse_renv_lock(
    lock_file_path: &str,
    known_licenses: &HashMap<String, License>,
    config: &FeludaConfig,
    no_local: bool,
) -> Vec<LicenseInfo> {
    let mut licenses = Vec::new();

    match fs::read_to_string(lock_file_path) {
        Ok(content) => match serde_json::from_str::<Value>(&content) {
            Ok(json) => {
                if let Some(packages) = json["Packages"].as_object() {
                    log(
                        LogLevel::Info,
                        &format!("Found {} packages in renv.lock", packages.len()),
                    );
                    log_debug("Packages", packages);

                    let deps = packages
                        .iter()
                        .map(|(name, pkg_info)| {
                            let version = pkg_info["Version"].as_str().unwrap_or("unknown");
                            (name.clone(), version.to_string())
                        })
                        .collect();
                    licenses = lookup_r_licenses(deps, known_licenses, config, no_local);
                } else {
                    log(LogLevel::Warn, "No 'Packages' section found in renv.lock");
                }
            }
            Err(err) => {
                log_error("Failed to parse renv.lock JSON", &err);
            }
        },
        Err(err) => {
            log_error("Failed to read renv.lock file", &err);
        }
    }

    licenses
}

fn parse_description_file(
    desc_file_path: &str,
    _max_depth: u32,
    known_licenses: &HashMap<String, License>,
    config: &FeludaConfig,
    no_local: bool,
) -> Vec<LicenseInfo> {
    let mut licenses = Vec::new();

    match fs::read_to_string(desc_file_path) {
        Ok(content) => {
            let direct_deps = parse_dcf_dependencies(&content);

            if direct_deps.is_empty() {
                log(LogLevel::Warn, "No dependencies found in DESCRIPTION file");
                return licenses;
            }

            log(
                LogLevel::Info,
                &format!(
                    "Found {} dependencies in DESCRIPTION file (direct dependencies only - use renv.lock for transitive dependencies)",
                    direct_deps.len()
                ),
            );

            licenses = lookup_r_licenses(direct_deps, known_licenses, config, no_local);
        }
        Err(err) => {
            log_error("Failed to read DESCRIPTION file", &err);
        }
    }

    licenses
}

fn parse_dcf_dependencies(content: &str) -> Vec<(String, String)> {
    let mut deps = Vec::new();
    let mut current_field = String::new();
    let mut current_value = String::new();

    for line in content.lines() {
        if line.starts_with(' ') || line.starts_with('\t') {
            current_value.push(' ');
            current_value.push_str(line.trim());
        } else if let Some((field, value)) = line.split_once(':') {
            if !current_field.is_empty() {
                process_dependency_field(&current_field, &current_value, &mut deps);
            }
            current_field = field.trim().to_string();
            current_value = value.trim().to_string();
        }
    }

    if !current_field.is_empty() {
        process_dependency_field(&current_field, &current_value, &mut deps);
    }

    deps
}

fn process_dependency_field(field: &str, value: &str, deps: &mut Vec<(String, String)>) {
    let dependency_fields = ["Imports", "Depends", "Suggests", "LinkingTo"];

    if !dependency_fields.contains(&field) {
        return;
    }

    for dep_part in value.split(',') {
        let dep_part = dep_part.trim();
        if dep_part.is_empty() || dep_part.starts_with("R (") {
            continue;
        }

        let (name, version) = if let Some((pkg, ver_spec)) = dep_part.split_once('(') {
            let pkg = pkg.trim();
            let ver = ver_spec
                .trim_end_matches(')')
                .trim()
                .replace(">=", "")
                .replace("<=", "")
                .replace(">", "")
                .replace("<", "")
                .replace("==", "")
                .trim()
                .to_string();
            (pkg.to_string(), ver)
        } else {
            (dep_part.to_string(), "latest".to_string())
        };

        deps.push((name, version));
    }
}

/// Look up each package's license on the shared lookup pool, keeping the order of `deps`.
fn lookup_r_licenses(
    deps: Vec<(String, String)>,
    known_licenses: &HashMap<String, License>,
    config: &FeludaConfig,
    no_local: bool,
) -> Vec<LicenseInfo> {
    // Listed once for the whole list: each listing spawns `Rscript`.
    let libraries = if no_local {
        Vec::new()
    } else {
        r_library_paths()
    };

    crate::languages::with_lookup_pool(config, || {
        deps.into_par_iter()
            .map(|(name, version)| {
                log(
                    LogLevel::Info,
                    &format!("Processing R package: {name} ({version})"),
                );

                let license = Some(fetch_license_for_r_package(&libraries, &name, &version));
                let is_restrictive =
                    is_license_restrictive(&license, known_licenses, config.strict);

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
                    ecosystem: Ecosystem::Cran,
                    sub_project: None,
                    qualifiers: Default::default(),
                    stated_license: None,
                }
            })
            .collect()
    })
}

pub fn fetch_license_for_r_dependency(name: &str, version: &str, no_local: bool) -> String {
    let libraries = if no_local {
        Vec::new()
    } else {
        r_library_paths()
    };
    fetch_license_for_r_package(&libraries, name, version)
}

/// [`fetch_license_for_r_dependency`] against library directories the caller already listed.
///
/// Checks installed local libraries first so offline runs and cached packages avoid network
/// requests, falling back to R-universe when no local license file is found (or when `libraries`
/// is empty under `--no-local`).
fn fetch_license_for_r_package(libraries: &[PathBuf], name: &str, version: &str) -> String {
    if let Some(license) = fetch_from_local_r_library(libraries, name) {
        return license;
    }

    if let Some(license) = fetch_license_from_r_universe(name) {
        return license;
    }

    log(
        LogLevel::Warn,
        &format!("No license found for {name} ({version})"),
    );
    format!("Unknown license for {name}: {version}")
}

fn fetch_license_from_r_universe(name: &str) -> Option<String> {
    let search_url = format!("https://r-universe.dev/api/search?q={name}&limit=1");
    log(
        LogLevel::Info,
        &format!("Fetching license from R-universe: {search_url}"),
    );

    let response = crate::http_stats::get(&search_url).ok()?;
    if !response.status().is_success() {
        log(
            LogLevel::Error,
            &format!(
                "Failed to fetch metadata for {name}: HTTP {}",
                response.status()
            ),
        );
        return None;
    }

    let json = response.json::<Value>().ok()?;
    let user = json["results"].as_array()?.first()?["_user"].as_str()?;

    let package_url = format!("https://{user}.r-universe.dev/api/packages/{name}");
    log(
        LogLevel::Info,
        &format!("Fetching package details from: {package_url}"),
    );

    let pkg_json = crate::http_stats::get(&package_url)
        .ok()?
        .json::<Value>()
        .ok()?;
    let license = pkg_json["License"].as_str()?;
    if license.is_empty() {
        return None;
    }

    log(
        LogLevel::Info,
        &format!("License found for {name}: {license}"),
    );
    Some(license.to_string())
}

/// Probe installed R packages for a bundled license file.
///
/// Installed packages live at `<lib>/<name>/`, where the library paths come from R's
/// `.libPaths()` (via `Rscript`) plus the `R_LIBS_USER`/`R_LIBS`/`R_LIBS_SITE` env vars.
fn fetch_from_local_r_library(libraries: &[PathBuf], name: &str) -> Option<String> {
    libraries
        .iter()
        .find_map(|lib| detect_license_in_dir(&lib.join(name)))
}

/// R library directories, from `.libPaths()` and the standard `R_LIBS*` env vars.
fn r_library_paths() -> Vec<PathBuf> {
    let mut paths = Vec::new();

    if let Ok(output) = crate::command::lookup(
        "Rscript",
        Command::new("Rscript").args(["-e", "cat(.libPaths(), sep=\"\\n\")"]),
    ) {
        if output.status.success() {
            let stdout = String::from_utf8_lossy(&output.stdout);
            for line in stdout.lines() {
                let line = line.trim();
                if !line.is_empty() {
                    paths.push(PathBuf::from(line));
                }
            }
        }
    }

    for var in ["R_LIBS_USER", "R_LIBS", "R_LIBS_SITE"] {
        if let Ok(value) = std::env::var(var) {
            for part in value.split([':', ';']) {
                let path = PathBuf::from(part);
                if !part.is_empty() && !paths.contains(&path) {
                    paths.push(path);
                }
            }
        }
    }

    paths
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    #[test]
    fn test_parse_dcf_dependencies() {
        let content = r#"Package: testpkg
Version: 1.0.0
Imports:
    dplyr (>= 1.0.0),
    ggplot2,
    tidyr (>= 1.2.0)
Suggests:
    testthat,
    knitr
"#;
        let deps = parse_dcf_dependencies(content);
        assert_eq!(deps.len(), 5);
        assert!(deps.iter().any(|(name, _)| name == "dplyr"));
        assert!(deps.iter().any(|(name, _)| name == "ggplot2"));
        assert!(deps.iter().any(|(name, _)| name == "tidyr"));
        assert!(deps.iter().any(|(name, _)| name == "testthat"));
        assert!(deps.iter().any(|(name, _)| name == "knitr"));
    }

    #[test]
    fn test_parse_dcf_dependencies_with_versions() {
        let content = r#"Imports: dplyr (>= 1.0.0), ggplot2 (>= 3.3.0)"#;
        let deps = parse_dcf_dependencies(content);
        assert_eq!(deps.len(), 2);

        let dplyr_dep = deps.iter().find(|(name, _)| name == "dplyr").unwrap();
        assert_eq!(dplyr_dep.1, "1.0.0");

        let ggplot2_dep = deps.iter().find(|(name, _)| name == "ggplot2").unwrap();
        assert_eq!(ggplot2_dep.1, "3.3.0");
    }

    #[test]
    fn test_parse_dcf_dependencies_ignores_r_version() {
        let content = r#"Depends: R (>= 4.0.0), dplyr"#;
        let deps = parse_dcf_dependencies(content);
        assert_eq!(deps.len(), 1);
        assert_eq!(deps[0].0, "dplyr");
    }

    #[test]
    fn test_fetch_from_local_r_library_via_env() {
        // A package name that won't collide with anything actually installed on the machine.
        let pkg_name = "feludaTestPkg";
        let temp_dir = TempDir::new().unwrap();
        let lib_dir = temp_dir.path();
        let pkg_dir = lib_dir.join(pkg_name);
        fs::create_dir_all(&pkg_dir).unwrap();
        fs::write(pkg_dir.join("LICENSE"), "MIT License\n\nCopyright (c) 2024").unwrap();

        // R_LIBS_USER points the probe at our temp library directory.
        temp_env::with_var("R_LIBS_USER", Some(lib_dir.to_str().unwrap()), || {
            assert_eq!(
                fetch_from_local_r_library(&r_library_paths(), pkg_name),
                Some("MIT".to_string())
            );
            assert_eq!(
                fetch_from_local_r_library(&r_library_paths(), "feludaNonexistentPkg"),
                None
            );
        });
    }

    #[test]
    fn test_fetch_license_for_r_package_prefers_local_library_over_r_universe() {
        // `dplyr` exists on R-universe (MIT), so writing a distinct local license proves local
        // files are checked before making any network request.
        let temp_dir = TempDir::new().unwrap();
        let pkg_dir = temp_dir.path().join("dplyr");
        fs::create_dir_all(&pkg_dir).unwrap();
        fs::write(
            pkg_dir.join("LICENSE"),
            "Apache License\nVersion 2.0, January 2004",
        )
        .unwrap();

        let libraries = vec![temp_dir.path().to_path_buf()];
        assert_eq!(
            fetch_license_for_r_package(&libraries, "dplyr", "1.0.9"),
            "Apache-2.0"
        );
    }

    #[test]
    fn test_fetch_license_for_r_dependency_no_local_skips_local_library() {
        let pkg_name = "feludaNoLocalOnlyPkg";
        let temp_dir = TempDir::new().unwrap();
        let pkg_dir = temp_dir.path().join(pkg_name);
        fs::create_dir_all(&pkg_dir).unwrap();
        fs::write(pkg_dir.join("LICENSE"), "MIT License\n\nCopyright (c) 2024").unwrap();

        temp_env::with_var(
            "R_LIBS_USER",
            Some(temp_dir.path().to_str().unwrap()),
            || {
                assert_eq!(
                    fetch_license_for_r_package(&[temp_dir.path().to_path_buf()], pkg_name, "1.0"),
                    "MIT"
                );
                let skipped = fetch_license_for_r_dependency(pkg_name, "1.0", true);
                assert!(
                    skipped.starts_with("Unknown license"),
                    "expected --no-local to skip local R library, got: {skipped}"
                );
            },
        );
    }

    #[test]
    fn test_parse_renv_lock() {
        let temp_dir = TempDir::new().unwrap();
        let lock_path = temp_dir.path().join("renv.lock");

        let lock_content = r#"{
  "R": {
    "Version": "4.2.0",
    "Repositories": []
  },
  "Packages": {
    "dplyr": {
      "Package": "dplyr",
      "Version": "1.0.9",
      "Source": "Repository",
      "Repository": "CRAN"
    },
    "ggplot2": {
      "Package": "ggplot2",
      "Version": "3.3.6",
      "Source": "Repository",
      "Repository": "CRAN"
    }
  }
}"#;

        fs::write(&lock_path, lock_content).unwrap();

        let known_licenses = HashMap::new();
        let config = FeludaConfig::default();
        let result = parse_renv_lock(lock_path.to_str().unwrap(), &known_licenses, &config, false);

        assert_eq!(result.len(), 2);
        assert!(result.iter().any(|info| info.name == "dplyr"));
        assert!(result.iter().any(|info| info.name == "ggplot2"));
    }

    #[test]
    fn test_analyze_r_licenses_description() {
        let temp_dir = TempDir::new().unwrap();
        let desc_path = temp_dir.path().join("DESCRIPTION");

        let desc_content = r#"Package: testpkg
Version: 1.0.0
Imports:
    dplyr (>= 1.0.0),
    ggplot2
"#;

        fs::write(&desc_path, desc_content).unwrap();

        let config = FeludaConfig::default();
        let result = analyze_r_licenses(desc_path.to_str().unwrap(), &config, false);

        assert!(!result.is_empty());
        assert!(result.iter().any(|info| info.name == "dplyr"));
        assert!(result.iter().any(|info| info.name == "ggplot2"));
    }

    #[test]
    fn test_analyze_r_licenses_empty_description() {
        let temp_dir = TempDir::new().unwrap();
        let desc_path = temp_dir.path().join("DESCRIPTION");

        fs::write(&desc_path, "Package: testpkg\nVersion: 1.0.0\n").unwrap();

        let config = FeludaConfig::default();
        let result = analyze_r_licenses(desc_path.to_str().unwrap(), &config, false);
        assert!(result.is_empty());
    }
}
