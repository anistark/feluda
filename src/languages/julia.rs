//! Julia projects: `Project.toml` and the `Manifest.toml` Pkg resolved it into.
//!
//! Resolution is left to Pkg. The manifest already pins every direct and transitive package to a
//! version and a git tree hash, so this module only reads it, finds each package where Pkg
//! installed it in a depot, and reads the license out of that directory. Packages that are not
//! installed fall back to their repository, taken from the manifest (`repo-url`) or from a
//! registry in the depot.

use rayon::prelude::*;
use std::collections::HashMap;
use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use toml::{Table, Value};

use crate::config::FeludaConfig;
use crate::debug::{log, log_error, LogLevel};
use crate::licenses::{
    detect_license_from_content, detect_license_in_dir, fetch_licenses_from_github,
    is_license_restrictive, read_license_text_in_dir, LicenseCompatibility, LicenseInfo,
};
use crate::purl::{Ecosystem, Qualifiers};

#[derive(Debug, Clone, PartialEq, Eq)]
struct JuliaDependency {
    name: String,
    uuid: Option<String>,
    version: String,
    tree_hash: Option<String>,
    path: Option<PathBuf>,
    repo_url: Option<String>,
    stdlib: bool,
}

pub fn analyze_julia_licenses(
    file_path: &str,
    config: &FeludaConfig,
    no_local: bool,
) -> Vec<LicenseInfo> {
    log(
        LogLevel::Info,
        &format!("Analyzing Julia dependencies from: {file_path}"),
    );

    let file_path = Path::new(file_path);
    let project_dir = file_path.parent().unwrap_or(Path::new("."));
    let project = read_toml(file_path).unwrap_or_default();

    let mut julia_version = None;
    let deps = match find_manifest(project_dir) {
        Some(manifest) => {
            log(
                LogLevel::Info,
                &format!("Reading resolved Julia manifest: {}", manifest.display()),
            );
            // A workspace manifest (Julia 1.12+) lists the project itself as a `path` entry.
            let own_uuid = project.get("uuid").and_then(Value::as_str);
            let table = read_toml(&manifest).unwrap_or_default();
            julia_version = table
                .get("julia_version")
                .and_then(Value::as_str)
                .map(str::to_string);
            parse_manifest(&table, project_dir)
                .into_iter()
                .filter(|dep| own_uuid.is_none() || dep.uuid.as_deref() != own_uuid)
                .collect()
        }
        None => {
            log(
                LogLevel::Warn,
                "No Manifest.toml found; only direct dependencies are reported. \
                 Run `julia --project -e 'using Pkg; Pkg.instantiate()'` to resolve them.",
            );
            parse_project(&project)
        }
    };

    if deps.is_empty() {
        log(LogLevel::Warn, "No Julia dependencies found");
        return Vec::new();
    }

    log(
        LogLevel::Info,
        &format!("Found {} Julia dependencies", deps.len()),
    );

    let known_licenses = match fetch_licenses_from_github() {
        Ok(licenses) => licenses,
        Err(err) => {
            log_error("Failed to fetch licenses from GitHub", &err);
            HashMap::new()
        }
    };

    let depots = depot_paths();
    let stdlib_dirs = if no_local {
        Vec::new()
    } else {
        stdlib_dirs(julia_version.as_deref(), &depots)
    };

    super::with_lookup_pool(config, || {
        deps.par_iter()
            .map(|dep| {
                let license = resolve_license(dep, &depots, &stdlib_dirs, no_local);
                let is_restrictive =
                    is_license_restrictive(&Some(license.clone()), &known_licenses, config.strict);

                let mut qualifiers = Qualifiers::new();
                if let Some(uuid) = &dep.uuid {
                    qualifiers.insert("uuid".to_string(), uuid.clone());
                }

                LicenseInfo {
                    name: dep.name.clone(),
                    version: dep.version.clone(),
                    license: Some(license.clone()),
                    is_restrictive,
                    compatibility: LicenseCompatibility::Unknown,
                    osi_status: crate::licenses::get_osi_status(&license),
                    ecosystem: Ecosystem::Julia,
                    sub_project: None,
                    qualifiers,
                    stated_license: None,
                }
            })
            .collect()
    })
}

fn read_toml(path: &Path) -> Option<Table> {
    let content = match fs::read_to_string(path) {
        Ok(content) => content,
        Err(err) => {
            log_error(&format!("Failed to read {}", path.display()), &err);
            return None;
        }
    };
    match content.parse::<Table>() {
        Ok(table) => Some(table),
        Err(err) => {
            log_error(&format!("Failed to parse {}", path.display()), &err);
            None
        }
    }
}

// =============================================================================
// MANIFEST DISCOVERY AND PARSING
// =============================================================================

/// The manifest Pkg would load for `project_dir`.
///
/// Pkg prefers `JuliaManifest.toml` over `Manifest.toml`, and a versioned
/// `Manifest-v1.11.toml` over the plain name when the running Julia matches. Feluda does not know
/// which Julia will run the project, so the plain names win and, failing them, the newest
/// versioned manifest is used.
fn find_manifest(project_dir: &Path) -> Option<PathBuf> {
    for name in ["JuliaManifest.toml", "Manifest.toml"] {
        let path = project_dir.join(name);
        if path.is_file() {
            return Some(path);
        }
    }

    let mut versioned: Vec<((u64, u64), PathBuf)> = fs::read_dir(project_dir)
        .ok()?
        .flatten()
        .filter_map(|entry| {
            let file_name = entry.file_name().into_string().ok()?;
            let version = file_name
                .strip_prefix("JuliaManifest-v")
                .or_else(|| file_name.strip_prefix("Manifest-v"))?
                .strip_suffix(".toml")?;
            let (major, minor) = version.split_once('.')?;
            Some(((major.parse().ok()?, minor.parse().ok()?), entry.path()))
        })
        .collect();
    versioned.sort();
    versioned.pop().map(|(_, path)| path)
}

/// Every package the manifest pins, standard libraries included.
///
/// Format 2 manifests keep packages under `[deps]`; format 1 manifests (Julia 1.0 to 1.6) keep
/// them at the top level. Either way each name maps to an array of entries, one per UUID.
fn parse_manifest(manifest: &Table, project_dir: &Path) -> Vec<JuliaDependency> {
    let packages = match manifest.get("deps").and_then(Value::as_table) {
        Some(deps) if manifest.contains_key("manifest_format") => deps,
        _ => manifest,
    };

    let mut deps: Vec<JuliaDependency> = packages
        .iter()
        .filter_map(|(name, entries)| Some((name, entries.as_array()?)))
        .flat_map(|(name, entries)| {
            entries
                .iter()
                .filter_map(Value::as_table)
                .map(move |entry| manifest_entry(name, entry, project_dir))
        })
        .collect();

    deps.sort_by(|a, b| a.name.cmp(&b.name).then_with(|| a.uuid.cmp(&b.uuid)));
    deps
}

fn manifest_entry(name: &str, entry: &Table, project_dir: &Path) -> JuliaDependency {
    let field = |key: &str| entry.get(key).and_then(Value::as_str).map(str::to_string);
    let tree_hash = field("git-tree-sha1");
    let path = field("path").map(|path| project_dir.join(path));
    let repo_url = field("repo-url");
    // Only a standard library, which ships inside Julia, has none of these.
    let stdlib = tree_hash.is_none() && path.is_none() && repo_url.is_none();
    JuliaDependency {
        name: name.to_string(),
        uuid: field("uuid"),
        version: field("version").unwrap_or_default(),
        tree_hash,
        path,
        repo_url,
        stdlib,
    }
}

/// Direct dependencies from `Project.toml`, used only when no manifest has been resolved.
fn parse_project(project: &Table) -> Vec<JuliaDependency> {
    let Some(deps) = project.get("deps").and_then(Value::as_table) else {
        return Vec::new();
    };
    let mut deps: Vec<JuliaDependency> = deps
        .iter()
        .map(|(name, uuid)| JuliaDependency {
            name: name.clone(),
            uuid: uuid.as_str().map(str::to_string),
            version: String::new(),
            tree_hash: None,
            path: None,
            repo_url: None,
            stdlib: false,
        })
        .collect();
    deps.sort_by(|a, b| a.name.cmp(&b.name));
    deps
}

// =============================================================================
// LICENSE RESOLUTION
// =============================================================================

fn resolve_license(
    dep: &JuliaDependency,
    depots: &[PathBuf],
    stdlib_dirs: &[PathBuf],
    no_local: bool,
) -> String {
    if dep.stdlib {
        return stdlib_license(&dep.name, stdlib_dirs);
    }

    if !no_local {
        if let Some(license) = installed_dir(dep, depots)
            .as_deref()
            .and_then(license_in_dir)
        {
            return license;
        }
    }

    let repo = dep
        .repo_url
        .clone()
        .or_else(|| registry_repo(dep.uuid.as_deref()?, depots));
    repo.as_deref()
        .and_then(fetch_license_from_repo)
        .unwrap_or_else(|| "Unknown".to_string())
}

fn license_in_dir(dir: &Path) -> Option<String> {
    // `detect_license_in_dir` matches canonical names only, and `License.md` is common among
    // Julia packages.
    detect_license_in_dir(dir).or_else(|| {
        read_license_text_in_dir(dir).and_then(|text| detect_license_from_content(&text))
    })
}

/// A standard library's license, read from the Julia installation that ships it.
///
/// Stdlibs maintained in their own repository carry its license file; the rest live in the Julia
/// repository and are under Julia's MIT license. A JLL stdlib wraps a prebuilt binary whose
/// license the installation does not ship, so it stays unresolved rather than reported as MIT.
fn stdlib_license(name: &str, stdlib_dirs: &[PathBuf]) -> String {
    if name.ends_with("_jll") {
        log(
            LogLevel::Warn,
            &format!("{name} wraps a binary bundled with Julia whose license is not shipped"),
        );
        return "Unknown".to_string();
    }
    match stdlib_dirs
        .iter()
        .map(|dir| dir.join(name))
        .find(|dir| dir.is_dir())
    {
        Some(dir) => license_in_dir(&dir).unwrap_or_else(|| "MIT".to_string()),
        None => {
            log(
                LogLevel::Warn,
                &format!("Julia standard library {name} not found in a Julia installation"),
            );
            "Unknown".to_string()
        }
    }
}

/// The `share/julia/stdlib/vX.Y` directories of the Julia installations Feluda can find, the
/// one matching the manifest's `julia_version` first.
///
/// Installations are found through `JULIA_BINDIR`, the `julia` on `PATH` and juliaup's installs
/// in the depots. Julia itself is never run.
fn stdlib_dirs(julia_version: Option<&str>, depots: &[PathBuf]) -> Vec<PathBuf> {
    let mut bindirs: Vec<PathBuf> = std::env::var_os("JULIA_BINDIR")
        .map(PathBuf::from)
        .into_iter()
        .collect();
    let exe = if cfg!(windows) { "julia.exe" } else { "julia" };
    if let Some(path) = std::env::var_os("PATH") {
        bindirs.extend(
            std::env::split_paths(&path)
                .map(|dir| dir.join(exe))
                .filter(|julia| julia.is_file())
                .filter_map(|julia| fs::canonicalize(julia).ok())
                .filter_map(|julia| julia.parent().map(Path::to_path_buf)),
        );
    }
    for depot in depots {
        if let Ok(installs) = fs::read_dir(depot.join("juliaup")) {
            bindirs.extend(installs.flatten().map(|install| install.path().join("bin")));
        }
    }

    let mut dirs: Vec<PathBuf> = bindirs
        .iter()
        .filter_map(|bindir| fs::read_dir(bindir.join("../share/julia/stdlib")).ok())
        .flat_map(|entries| entries.flatten().map(|entry| entry.path()))
        .filter_map(|dir| fs::canonicalize(dir).ok())
        .filter(|dir| dir.is_dir())
        .collect();
    dirs.sort();
    dirs.dedup();

    let wanted = julia_version.and_then(|version| {
        let mut parts = version.split('.');
        Some(format!("v{}.{}", parts.next()?, parts.next()?))
    });
    if let Some(wanted) = wanted {
        dirs.sort_by_key(|dir| !dir.ends_with(&wanted));
    }
    dirs
}

/// Where the package's sources are on disk: its `path` for a developed package, otherwise
/// `<depot>/packages/<name>/<slug>` in the first depot that has it.
fn installed_dir(dep: &JuliaDependency, depots: &[PathBuf]) -> Option<PathBuf> {
    if let Some(path) = &dep.path {
        return path.is_dir().then(|| path.clone());
    }
    let slug = version_slug(dep.uuid.as_deref()?, dep.tree_hash.as_deref()?)?;
    depots
        .iter()
        .map(|depot| depot.join("packages").join(&dep.name).join(&slug))
        .find(|dir| dir.is_dir())
}

/// The depots Pkg searches, from `JULIA_DEPOT_PATH` or `~/.julia`.
///
/// An empty entry in `JULIA_DEPOT_PATH` stands for the default depots, so the user depot is added
/// when the variable has one or is unset.
fn depot_paths() -> Vec<PathBuf> {
    let separator = if cfg!(windows) { ';' } else { ':' };
    let mut depots = Vec::new();
    let mut wants_default = true;

    if let Ok(value) = std::env::var("JULIA_DEPOT_PATH") {
        if !value.is_empty() {
            wants_default = false;
            for entry in value.split(separator) {
                if entry.is_empty() {
                    wants_default = true;
                } else {
                    depots.push(PathBuf::from(entry));
                }
            }
        }
    }

    if wants_default {
        if let Some(home) = dirs::home_dir() {
            let default = home.join(".julia");
            if !depots.contains(&default) {
                depots.push(default);
            }
        }
    }
    depots
}

/// The directory name Pkg gives an installed package version, as `Base.version_slug` computes it:
/// CRC-32C over the UUID (as a little-endian `UInt128`) and then the tree hash bytes, written as
/// five base-62 digits.
fn version_slug(uuid: &str, tree_hash: &str) -> Option<String> {
    let uuid = u128::from_str_radix(&uuid.replace('-', ""), 16).ok()?;
    if tree_hash.len() != 40 {
        return None;
    }
    let tree_hash = (0..40)
        .step_by(2)
        .map(|i| u8::from_str_radix(tree_hash.get(i..i + 2)?, 16).ok())
        .collect::<Option<Vec<u8>>>()?;

    let crc = crc32c(crc32c(0, &uuid.to_le_bytes()), &tree_hash);
    Some(slug(crc, 5))
}

fn slug(mut value: u32, digits: usize) -> String {
    const CHARS: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789";
    let base = CHARS.len() as u32;
    (0..digits)
        .map(|_| {
            let digit = value % base;
            value /= base;
            CHARS[digit as usize] as char
        })
        .collect()
}

fn crc32c(crc: u32, bytes: &[u8]) -> u32 {
    let mut crc = !crc;
    for &byte in bytes {
        crc ^= u32::from(byte);
        for _ in 0..8 {
            crc = if crc & 1 == 1 {
                (crc >> 1) ^ 0x82F6_3B78
            } else {
                crc >> 1
            };
        }
    }
    !crc
}

// =============================================================================
// REGISTRY LOOKUP
// =============================================================================

/// The repository a registry in the depot records for `uuid`.
fn registry_repo(uuid: &str, depots: &[PathBuf]) -> Option<String> {
    static REPOS: OnceLock<HashMap<String, String>> = OnceLock::new();
    REPOS
        .get_or_init(|| load_registry_repos(depots))
        .get(&uuid.to_ascii_lowercase())
        .cloned()
}

/// UUID to repository URL for every package in every registry the depots hold.
///
/// A registry is either a checked-out directory (`registries/General/Registry.toml`) or, as Pkg
/// installs it from a package server, a tarball named by `registries/General.toml`.
fn load_registry_repos(depots: &[PathBuf]) -> HashMap<String, String> {
    let mut repos = HashMap::new();
    for registries in depots.iter().map(|depot| depot.join("registries")) {
        let Ok(entries) = fs::read_dir(&registries) else {
            continue;
        };
        for path in entries.flatten().map(|entry| entry.path()) {
            let files = if path.join("Registry.toml").is_file() {
                registry_files_from_dir(&path)
            } else if path.extension().is_some_and(|ext| ext == "toml") {
                registry_files_from_tarball(&path, &registries)
            } else {
                continue;
            };
            for (uuid, repo) in repos_in_registry(&files) {
                repos.entry(uuid).or_insert(repo);
            }
        }
    }
    log(
        LogLevel::Info,
        &format!(
            "Loaded {} Julia packages from local registries",
            repos.len()
        ),
    );
    repos
}

type RegistryFiles = HashMap<String, String>;

fn registry_files_from_dir(dir: &Path) -> RegistryFiles {
    let mut files = RegistryFiles::new();
    let Some(registry) = fs::read_to_string(dir.join("Registry.toml")).ok() else {
        return files;
    };
    for path in package_paths(&registry) {
        let file = format!("{path}/Package.toml");
        if let Ok(content) = fs::read_to_string(dir.join(&file)) {
            files.insert(file, content);
        }
    }
    files.insert("Registry.toml".to_string(), registry);
    files
}

fn registry_files_from_tarball(descriptor: &Path, registries: &Path) -> RegistryFiles {
    let mut files = RegistryFiles::new();
    let Some(tarball) = read_toml(descriptor).and_then(|table| {
        table
            .get("path")?
            .as_str()
            .map(|path| registries.join(path))
    }) else {
        return files;
    };
    let Some(stream) = fs::File::open(&tarball)
        .and_then(|file| crate::image::store::decompress(Box::new(file)))
        .ok()
    else {
        return files;
    };

    let mut archive = tar::Archive::new(stream);
    let Ok(entries) = archive.entries() else {
        return files;
    };
    for mut entry in entries.flatten() {
        let Ok(path) = entry.path() else { continue };
        let path = path.to_string_lossy().trim_start_matches("./").to_string();
        if path != "Registry.toml" && !path.ends_with("/Package.toml") {
            continue;
        }
        let mut content = String::new();
        if entry.read_to_string(&mut content).is_ok() {
            files.insert(path, content);
        }
    }
    files
}

/// The `path` of every package `Registry.toml` lists.
fn package_paths(registry: &str) -> Vec<String> {
    registry
        .parse::<Table>()
        .ok()
        .and_then(|table| table.get("packages")?.as_table().cloned())
        .map(|packages| {
            packages
                .values()
                .filter_map(|package| package.get("path")?.as_str().map(str::to_string))
                .collect()
        })
        .unwrap_or_default()
}

fn repos_in_registry(files: &RegistryFiles) -> Vec<(String, String)> {
    let Some(registry) = files.get("Registry.toml") else {
        return Vec::new();
    };
    let Some(packages) = registry
        .parse::<Table>()
        .ok()
        .and_then(|table| table.get("packages")?.as_table().cloned())
    else {
        return Vec::new();
    };

    packages
        .iter()
        .filter_map(|(uuid, package)| {
            let path = package.get("path")?.as_str()?;
            let package_toml = files.get(&format!("{path}/Package.toml"))?;
            let repo = package_toml
                .parse::<Table>()
                .ok()?
                .get("repo")?
                .as_str()?
                .to_string();
            Some((uuid.to_ascii_lowercase(), repo))
        })
        .collect()
}

// =============================================================================
// REPOSITORY LOOKUP
// =============================================================================

/// The SPDX id GitHub detected for the repository's default branch.
fn fetch_license_from_repo(repo_url: &str) -> Option<String> {
    let (owner, repo) = github_owner_repo(repo_url)?;
    let url = format!("https://api.github.com/repos/{owner}/{repo}/license");
    log(LogLevel::Info, &format!("Fetching license from: {url}"));

    let client = crate::http_stats::client_builder().build().ok()?;
    let response = crate::http_stats::send(&url, || {
        let mut request = client
            .get(&url)
            .header("Accept", "application/vnd.github+json");
        if let Some(token) = crate::licenses::get_github_token() {
            request = request.header("Authorization", format!("Bearer {token}"));
        }
        request.send()
    })
    .ok()?;
    if !response.status().is_success() {
        return None;
    }

    let json: serde_json::Value = response.json().ok()?;
    if let Some(id) = json["license"]["spdx_id"]
        .as_str()
        .filter(|id| !id.is_empty() && *id != "NOASSERTION")
    {
        return Some(id.to_string());
    }

    // GitHub does not recognise the "MIT \"Expat\" License" preamble most Julia packages carry.
    // The raw file is served outside the API rate limit.
    let download_url = json["download_url"].as_str()?;
    let text = crate::http_stats::get(download_url).ok()?.text().ok()?;
    detect_license_from_content(&text)
}

fn github_owner_repo(repo_url: &str) -> Option<(String, String)> {
    let rest = repo_url
        .trim()
        .strip_prefix("git@github.com:")
        .or_else(|| repo_url.split_once("github.com/").map(|(_, rest)| rest))?;
    let mut parts = rest.trim_end_matches('/').splitn(3, '/');
    let owner = parts.next().filter(|s| !s.is_empty())?;
    let repo = parts.next()?.trim_end_matches(".git");
    (!repo.is_empty()).then(|| (owner.to_string(), repo.to_string()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    #[test]
    fn version_slug_matches_julia() {
        // `Base.version_slug(UUID("66dad0bd-aa9a-41b7-9441-69ab47430ed8"),
        //   SHA1("9876e1e164b144ca45e9e3198d0b689cadfed9ff"))` in Julia 1.13.
        assert_eq!(
            version_slug(
                "66dad0bd-aa9a-41b7-9441-69ab47430ed8",
                "9876e1e164b144ca45e9e3198d0b689cadfed9ff"
            )
            .as_deref(),
            Some(EXPECTED_ALIASTABLES_SLUG)
        );
    }

    const EXPECTED_ALIASTABLES_SLUG: &str = "N6kwW";

    #[test]
    fn version_slug_rejects_malformed_input() {
        assert_eq!(version_slug("not-a-uuid", &"0".repeat(40)), None);
        assert_eq!(
            version_slug("66dad0bd-aa9a-41b7-9441-69ab47430ed8", "abc"),
            None
        );
    }

    #[test]
    fn crc32c_check_value() {
        assert_eq!(crc32c(0, b"123456789"), 0xE306_9283);
    }

    #[test]
    fn parses_format_2_manifest_with_stdlibs() {
        let manifest: Table = r#"
julia_version = "1.11.1"
manifest_format = "2.0"

[[deps.JSON]]
deps = ["Dates"]
git-tree-sha1 = "31e996f0a15c7b280ba9f76636b3ff9e2ae58c9a"
uuid = "682c06a0-de6a-54ab-a142-c8b1cf79cde6"
version = "0.21.4"

[[deps.Dates]]
uuid = "ade2ca70-3891-5945-98fb-dc099432e06a"
version = "1.11.0"

[[deps.MyLocal]]
path = "dev/MyLocal"
uuid = "11111111-2222-3333-4444-555555555555"
version = "0.1.0"

[[deps.Forked]]
git-tree-sha1 = "0123456789abcdef0123456789abcdef01234567"
repo-rev = "main"
repo-url = "https://github.com/someone/Forked.jl.git"
uuid = "99999999-2222-3333-4444-555555555555"
version = "0.2.0"
"#
        .parse()
        .unwrap();

        let deps = parse_manifest(&manifest, Path::new("/proj"));
        let names: Vec<&str> = deps.iter().map(|d| d.name.as_str()).collect();
        assert_eq!(names, ["Dates", "Forked", "JSON", "MyLocal"]);
        assert_eq!(
            deps.iter().map(|d| d.stdlib).collect::<Vec<_>>(),
            [true, false, false, false]
        );
        assert_eq!(deps[2].version, "0.21.4");
        assert_eq!(deps[3].path, Some(PathBuf::from("/proj/dev/MyLocal")));
        assert_eq!(
            deps[1].repo_url.as_deref(),
            Some("https://github.com/someone/Forked.jl.git")
        );
    }

    #[test]
    fn parses_format_1_manifest() {
        let manifest: Table = r#"
[[JSON]]
deps = ["Dates"]
git-tree-sha1 = "31e996f0a15c7b280ba9f76636b3ff9e2ae58c9a"
uuid = "682c06a0-de6a-54ab-a142-c8b1cf79cde6"
version = "0.21.4"

[[Dates]]
uuid = "ade2ca70-3891-5945-98fb-dc099432e06a"
"#
        .parse()
        .unwrap();

        let deps = parse_manifest(&manifest, Path::new("."));
        let names: Vec<&str> = deps.iter().map(|d| d.name.as_str()).collect();
        assert_eq!(names, ["Dates", "JSON"]);
        assert!(deps[0].stdlib);
    }

    #[test]
    fn parses_project_deps_without_manifest() {
        let project: Table = r#"
name = "Demo"
[deps]
JSON = "682c06a0-de6a-54ab-a142-c8b1cf79cde6"
"#
        .parse()
        .unwrap();
        let deps = parse_project(&project);
        assert_eq!(deps.len(), 1);
        assert_eq!(
            deps[0].uuid.as_deref(),
            Some("682c06a0-de6a-54ab-a142-c8b1cf79cde6")
        );
        assert!(deps[0].version.is_empty());
    }

    #[test]
    fn finds_manifest_variants() {
        let dir = TempDir::new().unwrap();
        assert_eq!(find_manifest(dir.path()), None);

        fs::write(dir.path().join("Manifest-v1.10.toml"), "").unwrap();
        fs::write(dir.path().join("Manifest-v1.11.toml"), "").unwrap();
        assert_eq!(
            find_manifest(dir.path()),
            Some(dir.path().join("Manifest-v1.11.toml"))
        );

        fs::write(dir.path().join("Manifest.toml"), "").unwrap();
        assert_eq!(
            find_manifest(dir.path()),
            Some(dir.path().join("Manifest.toml"))
        );

        fs::write(dir.path().join("JuliaManifest.toml"), "").unwrap();
        assert_eq!(
            find_manifest(dir.path()),
            Some(dir.path().join("JuliaManifest.toml"))
        );
    }

    #[test]
    fn finds_installed_package_in_depot() {
        let depot = TempDir::new().unwrap();
        let dep = JuliaDependency {
            name: "AliasTables".to_string(),
            uuid: Some("66dad0bd-aa9a-41b7-9441-69ab47430ed8".to_string()),
            version: "1.1.3".to_string(),
            tree_hash: Some("9876e1e164b144ca45e9e3198d0b689cadfed9ff".to_string()),
            path: None,
            repo_url: None,
            stdlib: false,
        };
        let dir = depot
            .path()
            .join("packages/AliasTables")
            .join(EXPECTED_ALIASTABLES_SLUG);
        fs::create_dir_all(&dir).unwrap();
        fs::write(
            dir.join("LICENSE"),
            "MIT License\n\nPermission is hereby granted, free of charge, to any person obtaining a copy\n\
             of this software and associated documentation files (the \"Software\"), to deal\n\
             in the Software without restriction, including without limitation the rights\n\
             to use, copy, modify, merge, publish, distribute, sublicense, and/or sell\n\
             copies of the Software, and to permit persons to whom the Software is\n\
             furnished to do so, subject to the following conditions:\n",
        )
        .unwrap();

        let depots = vec![depot.path().to_path_buf()];
        assert_eq!(installed_dir(&dep, &depots), Some(dir));
        assert_eq!(resolve_license(&dep, &depots, &[], false), "MIT");
    }

    #[test]
    fn reads_repo_from_unpacked_registry() {
        let depot = TempDir::new().unwrap();
        let registry = depot.path().join("registries/General");
        fs::create_dir_all(registry.join("J/JSON")).unwrap();
        fs::write(
            registry.join("Registry.toml"),
            "name = \"General\"\n[packages]\n682c06a0-de6a-54ab-a142-c8b1cf79cde6 = { name = \"JSON\", path = \"J/JSON\" }\n",
        )
        .unwrap();
        fs::write(
            registry.join("J/JSON/Package.toml"),
            "name = \"JSON\"\nuuid = \"682c06a0-de6a-54ab-a142-c8b1cf79cde6\"\nrepo = \"https://github.com/JuliaIO/JSON.jl.git\"\n",
        )
        .unwrap();

        let repos = load_registry_repos(&[depot.path().to_path_buf()]);
        assert_eq!(
            repos
                .get("682c06a0-de6a-54ab-a142-c8b1cf79cde6")
                .map(String::as_str),
            Some("https://github.com/JuliaIO/JSON.jl.git")
        );
    }

    fn registry_tar() -> Vec<u8> {
        let mut builder = tar::Builder::new(Vec::new());
        let mut add = |path: &str, content: &str| {
            let mut header = tar::Header::new_gnu();
            header.set_size(content.len() as u64);
            header.set_mode(0o644);
            header.set_cksum();
            builder
                .append_data(&mut header, path, content.as_bytes())
                .unwrap();
        };
        add(
            "Registry.toml",
            "[packages]\n682c06a0-de6a-54ab-a142-c8b1cf79cde6 = { name = \"JSON\", path = \"J/JSON\" }\n",
        );
        add(
            "J/JSON/Package.toml",
            "repo = \"https://github.com/JuliaIO/JSON.jl.git\"\n",
        );
        builder.into_inner().unwrap()
    }

    fn assert_registry_tarball(file_name: &str, bytes: Vec<u8>) {
        let depot = TempDir::new().unwrap();
        let registries = depot.path().join("registries");
        fs::create_dir_all(&registries).unwrap();
        fs::write(
            registries.join("General.toml"),
            format!("path = \"{file_name}\"\nuuid = \"23338594-aafe-5451-b93e-139f81909106\"\n"),
        )
        .unwrap();
        fs::write(registries.join(file_name), bytes).unwrap();

        let repos = load_registry_repos(&[depot.path().to_path_buf()]);
        assert_eq!(
            repos
                .get("682c06a0-de6a-54ab-a142-c8b1cf79cde6")
                .map(String::as_str),
            Some("https://github.com/JuliaIO/JSON.jl.git"),
            "{file_name}"
        );
    }

    #[test]
    fn reads_repo_from_gzip_registry_tarball() {
        use std::io::Write;
        let mut encoder = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
        encoder.write_all(&registry_tar()).unwrap();
        assert_registry_tarball("General.tar.gz", encoder.finish().unwrap());
    }

    #[test]
    fn reads_repo_from_zstd_registry_tarball() {
        let compressed = ruzstd::encoding::compress_to_vec(
            registry_tar().as_slice(),
            ruzstd::encoding::CompressionLevel::Fastest,
        );
        assert_registry_tarball("General.tar.zst", compressed);
    }

    #[test]
    fn detects_license_md_with_mixed_case() {
        let dir = TempDir::new().unwrap();
        fs::write(
            dir.path().join("License.md"),
            "Copyright (c) 2013 Someone\n\n\
             Permission is hereby granted, free of charge, to any person obtaining a copy of this \
             software and associated documentation files (the \"Software\"), to deal in the Software \
             without restriction, including without limitation the rights to use, copy, modify, \
             merge, publish, distribute, sublicense, and/or sell copies of the Software, and to \
             permit persons to whom the Software is furnished to do so, subject to the following \
             conditions:\n\nThe above copyright notice and this permission notice shall be included \
             in all copies or substantial portions of the Software.\n",
        )
        .unwrap();
        let dep = JuliaDependency {
            name: "OrderedCollections".to_string(),
            uuid: None,
            version: "1.0.0".to_string(),
            tree_hash: None,
            path: Some(dir.path().to_path_buf()),
            repo_url: None,
            stdlib: false,
        };
        assert_eq!(resolve_license(&dep, &[], &[], false), "MIT");
    }

    #[test]
    fn stdlib_license_comes_from_the_julia_installation() {
        let install = TempDir::new().unwrap();
        let stdlib = install.path().join("share/julia/stdlib/v1.11");
        fs::create_dir_all(stdlib.join("Dates")).unwrap();
        fs::create_dir_all(stdlib.join("SparseArrays")).unwrap();
        fs::write(
            stdlib.join("SparseArrays/LICENSE.md"),
            "Apache License\nVersion 2.0, January 2004\nhttp://www.apache.org/licenses/\n",
        )
        .unwrap();
        let dirs = vec![stdlib];

        assert_eq!(stdlib_license("Dates", &dirs), "MIT");
        assert_eq!(stdlib_license("SparseArrays", &dirs), "Apache-2.0");
        assert_eq!(stdlib_license("SuiteSparse_jll", &dirs), "Unknown");
        assert_eq!(stdlib_license("Missing", &dirs), "Unknown");
        assert_eq!(stdlib_license("Dates", &[]), "Unknown");
    }

    #[test]
    fn stdlib_dirs_prefer_the_manifest_julia_version() {
        let depot = TempDir::new().unwrap();
        for version in ["julia-1.10.5", "julia-1.11.1"] {
            let minor = &version["julia-".len()..version.rfind('.').unwrap()];
            fs::create_dir_all(depot.path().join("juliaup").join(version).join("bin")).unwrap();
            fs::create_dir_all(
                depot
                    .path()
                    .join("juliaup")
                    .join(version)
                    .join(format!("share/julia/stdlib/v{minor}")),
            )
            .unwrap();
        }
        let depots = vec![depot.path().to_path_buf()];

        for (version, first) in [("1.10.5", "v1.10"), ("1.11.1", "v1.11")] {
            let dirs = stdlib_dirs(Some(version), &depots);
            let found: Vec<_> = dirs
                .iter()
                .filter(|d| d.starts_with(depot.path().canonicalize().unwrap()))
                .collect();
            assert_eq!(found.len(), 2);
            assert!(found[0].ends_with(first), "{version}: {found:?}");
        }
    }

    #[test]
    fn github_owner_repo_forms() {
        let expected = Some(("JuliaIO".to_string(), "JSON.jl".to_string()));
        assert_eq!(
            github_owner_repo("https://github.com/JuliaIO/JSON.jl.git"),
            expected
        );
        assert_eq!(
            github_owner_repo("https://github.com/JuliaIO/JSON.jl"),
            expected
        );
        assert_eq!(
            github_owner_repo("git@github.com:JuliaIO/JSON.jl.git"),
            expected
        );
        assert_eq!(github_owner_repo("https://gitlab.com/a/b.git"), None);
    }
}
