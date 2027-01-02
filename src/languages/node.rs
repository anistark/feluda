use rayon::prelude::*;
use semver::{Version, VersionReq};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Arc, LazyLock, Mutex, OnceLock};

use crate::debug::{log, log_debug, log_error, LogLevel};
use crate::licenses::{
    detect_license_in_dir, fetch_licenses_from_github, is_license_restrictive,
    LicenseCompatibility, LicenseInfo,
};
use crate::purl::Ecosystem;

/// Type alias for dependency detection
type DependencyDetector = fn(&Path) -> Result<HashMap<String, String>, String>;

/// Structure representing a package.json file
#[derive(Deserialize, Serialize, Debug)]
pub struct PackageJson {
    pub dependencies: Option<HashMap<String, String>>,
    #[serde(rename = "devDependencies")]
    pub dev_dependencies: Option<HashMap<String, String>>,
    #[serde(rename = "peerDependencies")]
    pub peer_dependencies: Option<HashMap<String, String>>,
    #[serde(rename = "optionalDependencies")]
    pub optional_dependencies: Option<HashMap<String, String>>,
}

impl PackageJson {
    /// Get all dependencies from package.json (production + dev + peer + optional)
    #[allow(dead_code)]
    pub fn get_all_dependencies(&self) -> HashMap<String, String> {
        let mut all_dependencies: HashMap<String, String> = HashMap::new();

        if let Some(deps) = &self.dependencies {
            all_dependencies.extend(deps.clone());
        }
        if let Some(dev_deps) = &self.dev_dependencies {
            all_dependencies.extend(dev_deps.clone());
        }
        if let Some(peer_deps) = &self.peer_dependencies {
            all_dependencies.extend(peer_deps.clone());
        }
        if let Some(opt_deps) = &self.optional_dependencies {
            all_dependencies.extend(opt_deps.clone());
        }

        all_dependencies
    }
}

/// Recursive dependency resolver
struct DependencyResolver {
    resolved_cache: HashMap<String, PackageMetadata>,
    processing_stack: HashSet<String>,
}

#[derive(Debug, Clone)]
#[allow(dead_code)]
struct PackageMetadata {
    name: String,
    version: String,
    license: Option<String>,
    dependencies: HashMap<String, String>,
}

impl DependencyResolver {
    fn new() -> Self {
        Self {
            resolved_cache: HashMap::new(),
            processing_stack: HashSet::new(),
        }
    }

    fn resolve_recursive_dependencies(
        &mut self,
        package_json_path: &str,
        max_depth: usize,
    ) -> Result<HashMap<String, String>, String> {
        let root_package = self.parse_local_package_json(package_json_path)?;
        let mut all_dependencies = HashMap::new();

        let to_resolve = root_package.dependencies.clone();
        self.resolve_dependencies_recursive(to_resolve, &mut all_dependencies, 0, max_depth)?;

        Ok(all_dependencies)
    }

    fn resolve_dependencies_recursive(
        &mut self,
        dependencies: HashMap<String, String>,
        all_deps: &mut HashMap<String, String>,
        current_depth: usize,
        max_depth: usize,
    ) -> Result<(), String> {
        if current_depth >= max_depth {
            return Ok(());
        }

        for (name, version_spec) in dependencies {
            if all_deps.contains_key(&name) || self.processing_stack.contains(&name) {
                continue;
            }

            self.processing_stack.insert(name.clone());

            match self.resolve_package_metadata(&name, &version_spec) {
                Ok(metadata) => {
                    all_deps.insert(name.clone(), metadata.version.clone());
                    self.resolve_dependencies_recursive(
                        metadata.dependencies,
                        all_deps,
                        current_depth + 1,
                        max_depth,
                    )?;
                }
                Err(_) => {
                    all_deps.insert(name.clone(), clean_version_string(&version_spec));
                }
            }

            self.processing_stack.remove(&name);
        }

        Ok(())
    }

    fn resolve_package_metadata(
        &mut self,
        name: &str,
        version_spec: &str,
    ) -> Result<PackageMetadata, String> {
        let cache_key = format!("{name}@{version_spec}");

        if let Some(cached) = self.resolved_cache.get(&cache_key) {
            return Ok(cached.clone());
        }

        let metadata = self.fetch_package_metadata_from_registry(name, version_spec)?;
        self.resolved_cache.insert(cache_key, metadata.clone());
        Ok(metadata)
    }

    fn fetch_package_metadata_from_registry(
        &self,
        name: &str,
        version_spec: &str,
    ) -> Result<PackageMetadata, String> {
        let clean_version = clean_version_string(version_spec);
        let url = if clean_version == "latest" || clean_version.is_empty() {
            format!("https://registry.npmjs.org/{name}")
        } else {
            format!("https://registry.npmjs.org/{name}/{clean_version}")
        };

        let response =
            crate::http_stats::get(&url).map_err(|e| format!("Registry request failed: {e}"))?;

        if !response.status().is_success() {
            return Err(format!("Registry returned status: {}", response.status()));
        }

        let json: Value = response
            .json()
            .map_err(|e| format!("Failed to parse registry response: {e}"))?;

        self.parse_registry_metadata(&json, name, &clean_version)
    }

    fn parse_registry_metadata(
        &self,
        json: &Value,
        name: &str,
        requested_version: &str,
    ) -> Result<PackageMetadata, String> {
        let version_to_use = if requested_version == "latest" {
            json.get("dist-tags")
                .and_then(|tags| tags.get("latest"))
                .and_then(|v| v.as_str())
                .unwrap_or("latest")
        } else {
            requested_version
        };

        let version_data = if let Some(versions) = json.get("versions") {
            if let Some(specific_version) = versions.get(version_to_use) {
                specific_version
            } else {
                json
            }
        } else {
            json
        };

        let license = version_data
            .get("license")
            .and_then(|l| l.as_str())
            .or_else(|| {
                version_data
                    .get("licenses")
                    .and_then(|ls| ls.as_array())
                    .and_then(|arr| arr.first())
                    .and_then(|first| first.get("type"))
                    .and_then(|t| t.as_str())
            })
            .map(String::from);

        let dependencies = self.extract_dependencies_from_json(version_data, "dependencies");

        Ok(PackageMetadata {
            name: name.to_string(),
            version: version_to_use.to_string(),
            license,
            dependencies,
        })
    }

    fn extract_dependencies_from_json(
        &self,
        json: &Value,
        dep_type: &str,
    ) -> HashMap<String, String> {
        json.get(dep_type)
            .and_then(|deps| deps.as_object())
            .map(|obj| {
                obj.iter()
                    .map(|(k, v)| (k.clone(), v.as_str().unwrap_or("*").to_string()))
                    .collect()
            })
            .unwrap_or_default()
    }

    fn parse_local_package_json(&self, path: &str) -> Result<PackageMetadata, String> {
        let content = std::fs::read_to_string(path)
            .map_err(|e| format!("Failed to read package.json: {e}"))?;

        let json: Value = serde_json::from_str(&content)
            .map_err(|e| format!("Failed to parse package.json: {e}"))?;

        let dependencies = self.extract_dependencies_from_json(&json, "dependencies");

        Ok(PackageMetadata {
            name: "root".to_string(),
            version: "0.0.0".to_string(),
            license: None,
            dependencies,
        })
    }
}

#[allow(dead_code)]
pub fn analyze_js_licenses(package_json_path: &str) -> Vec<LicenseInfo> {
    let config = crate::config::load_config().unwrap_or_default();
    analyze_js_licenses_with_config(package_json_path, &config, false)
}

pub fn analyze_js_licenses_with_no_local(
    package_json_path: &str,
    no_local: bool,
) -> Vec<LicenseInfo> {
    let config = crate::config::load_config().unwrap_or_default();
    analyze_js_licenses_with_config(package_json_path, &config, no_local)
}

pub fn analyze_js_licenses_with_config(
    package_json_path: &str,
    config: &crate::config::FeludaConfig,
    no_local: bool,
) -> Vec<LicenseInfo> {
    log(
        LogLevel::Info,
        &format!("Analyzing JavaScript dependencies from: {package_json_path}"),
    );

    let project_root = Path::new(package_json_path)
        .parent()
        .unwrap_or(Path::new("."));

    let all_dependencies: Vec<(String, String)> = if project_root.join("pnpm-lock.yaml").exists() {
        log(
            LogLevel::Info,
            "Detected pnpm project - using specialized pnpm analysis",
        );
        analyze_pnpm_project(project_root)
    } else {
        log(LogLevel::Info, "Using general npm/yarn analysis");
        try_all_dependency_detection_methods(project_root, package_json_path)
            .into_iter()
            .collect()
    };

    if all_dependencies.is_empty() {
        log(LogLevel::Warn, "No dependencies found using any method");
        return Vec::new();
    }

    log(
        LogLevel::Info,
        &format!(
            "Successfully found {} total dependencies",
            all_dependencies.len()
        ),
    );
    log_debug(
        "All detected dependencies (first 20)",
        &all_dependencies.iter().take(20).collect::<Vec<_>>(),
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

    let mut attribution = if project_root.join("pnpm-lock.yaml").exists() {
        build_pnpm_workspace_attribution(project_root)
    } else {
        HashMap::new()
    };
    if attribution.is_empty() {
        attribution = build_npm_workspace_attribution(project_root, package_json_path);
    }
    if !attribution.is_empty() {
        log(
            LogLevel::Info,
            &format!(
                "Built workspace attribution for {} unique deps across members",
                attribution.len()
            ),
        );
    }

    // Read the npm registry configuration once for the whole project, before the parallel
    // lookups, so every worker shares the same answer and npm config is not spawned per thread.
    let npm_config = npm_project_config(project_root);

    // Process dependencies in parallel
    all_dependencies
        .par_iter()
        .map(|(name, version)| {
            let license =
                get_license_for_package(project_root, npm_config.as_ref(), name, version, no_local);
            let is_restrictive =
                is_license_restrictive(&Some(license.clone()), &known_licenses, config.strict);

            if is_restrictive {
                log(
                    LogLevel::Warn,
                    &format!("Restrictive license found: {license} for {name}"),
                );
            }

            let sub_project = attribution
                .get(name)
                .map(|members| members.iter().cloned().collect::<Vec<_>>().join(", "));

            LicenseInfo {
                name: name.to_string(),
                version: clean_version_string(version),
                license: Some(license.clone()),
                is_restrictive,
                compatibility: LicenseCompatibility::Unknown,
                osi_status: crate::licenses::get_osi_status(&license),
                ecosystem: Ecosystem::Npm,
                sub_project,
                qualifiers: Default::default(),
                stated_license: None,
            }
        })
        .collect()
}

/// Build a map from dep name -> set of workspace member names that declare it.
///
/// Returns an empty map for non-workspace projects. The root package's own deps are
/// attributed to the root package name (or "root" if unnamed).
fn build_npm_workspace_attribution(
    project_root: &Path,
    package_json_path: &str,
) -> HashMap<String, std::collections::BTreeSet<String>> {
    let mut attribution: HashMap<String, std::collections::BTreeSet<String>> = HashMap::new();

    let root_content = match fs::read_to_string(package_json_path) {
        Ok(c) => c,
        Err(_) => return attribution,
    };
    let root_json: Value = match serde_json::from_str(&root_content) {
        Ok(v) => v,
        Err(_) => return attribution,
    };

    let workspaces = match root_json.get("workspaces") {
        Some(w) => w,
        None => return attribution,
    };

    log(LogLevel::Info, "Building npm workspace attribution map");

    let patterns: Vec<&str> = if let Some(arr) = workspaces.as_array() {
        arr.iter().filter_map(|v| v.as_str()).collect()
    } else if let Some(obj) = workspaces.as_object() {
        obj.get("packages")
            .and_then(|p| p.as_array())
            .map(|arr| arr.iter().filter_map(|v| v.as_str()).collect())
            .unwrap_or_default()
    } else {
        return attribution;
    };

    let root_name = root_json
        .get("name")
        .and_then(|v| v.as_str())
        .map(String::from)
        .unwrap_or_else(|| "root".to_string());
    record_direct_deps_from_json(&root_json, &root_name, &mut attribution);

    for pattern in patterns {
        for dir in expand_workspace_pattern(project_root, pattern) {
            let pkg_json = dir.join("package.json");
            if !pkg_json.exists() {
                continue;
            }
            let content = match fs::read_to_string(&pkg_json) {
                Ok(c) => c,
                Err(_) => continue,
            };
            let json: Value = match serde_json::from_str(&content) {
                Ok(v) => v,
                Err(_) => continue,
            };

            let member_name = json
                .get("name")
                .and_then(|v| v.as_str())
                .map(String::from)
                .unwrap_or_else(|| {
                    dir.file_name()
                        .and_then(|n| n.to_str())
                        .unwrap_or("unknown")
                        .to_string()
                });

            record_direct_deps_from_json(&json, &member_name, &mut attribution);
        }
    }

    attribution
}

fn record_direct_deps_from_json(
    json: &Value,
    member_name: &str,
    attribution: &mut HashMap<String, std::collections::BTreeSet<String>>,
) {
    for key in [
        "dependencies",
        "devDependencies",
        "peerDependencies",
        "optionalDependencies",
    ] {
        if let Some(deps) = json.get(key).and_then(|v| v.as_object()) {
            for dep_name in deps.keys() {
                attribution
                    .entry(dep_name.clone())
                    .or_default()
                    .insert(member_name.to_string());
            }
        }
    }
}

fn expand_workspace_pattern(project_root: &Path, pattern: &str) -> Vec<PathBuf> {
    let mut result = Vec::new();
    if let Some(stripped) = pattern.strip_suffix("/*") {
        let parent = project_root.join(stripped);
        if parent.is_dir() {
            if let Ok(entries) = fs::read_dir(&parent) {
                for entry in entries.flatten() {
                    let p = entry.path();
                    if p.is_dir() {
                        result.push(p);
                    }
                }
            }
        }
    } else {
        let p = project_root.join(pattern);
        if p.is_dir() {
            result.push(p);
        }
    }
    result
}

fn try_all_dependency_detection_methods(
    project_root: &Path,
    package_json_path: &str,
) -> HashMap<String, String> {
    // Also called for every workspace member, whose package.json nothing else looks at first.
    crate::unreadable::check(Path::new(package_json_path));
    let mut all_deps = HashMap::new();

    // pnpm
    if project_root.join("pnpm-lock.yaml").exists() {
        log(LogLevel::Info, "pnpm dependency detection...");

        for method in get_pnpm_methods() {
            if let Ok(deps) = method(project_root) {
                if !deps.is_empty() {
                    log(
                        LogLevel::Info,
                        &format!("pnpm method found {} dependencies", deps.len()),
                    );
                    all_deps.extend(deps);
                }
            }
        }
    }

    // yarn
    if all_deps.is_empty() && project_root.join("yarn.lock").exists() {
        log(LogLevel::Info, "yarn dependency detection...");

        for method in get_yarn_methods() {
            if let Ok(deps) = method(project_root) {
                if !deps.is_empty() {
                    log(
                        LogLevel::Info,
                        &format!("yarn method found {} dependencies", deps.len()),
                    );
                    all_deps.extend(deps);
                    break;
                }
            }
        }
    }

    // npm ls
    if all_deps.is_empty() {
        log(LogLevel::Info, "npm dependency detection...");

        for method in get_npm_methods() {
            if let Ok(deps) = method(project_root) {
                if !deps.is_empty() {
                    log(
                        LogLevel::Info,
                        &format!("npm method found {} dependencies", deps.len()),
                    );
                    all_deps.extend(deps);
                    break;
                }
            }
        }
    }

    // node_modules
    if all_deps.len() < 50 {
        log(LogLevel::Info, "node_modules scanning...");

        if let Ok(scanned_deps) = comprehensive_node_modules_scan(project_root) {
            log(
                LogLevel::Info,
                &format!(
                    "node_modules scan found {} additional dependencies",
                    scanned_deps.len()
                ),
            );
            all_deps.extend(scanned_deps);
        }
    }

    // Lockfile parsing
    if let Ok(lockfile_deps) = parse_lockfiles(project_root) {
        log(
            LogLevel::Info,
            &format!(
                "Lockfile parsing found {} additional dependencies",
                lockfile_deps.len()
            ),
        );
        all_deps.extend(lockfile_deps);
    }

    // Workspace detection
    if let Ok(workspace_deps) = detect_workspace_dependencies(project_root, package_json_path) {
        log(
            LogLevel::Info,
            &format!(
                "Workspace detection found {} additional dependencies",
                workspace_deps.len()
            ),
        );
        all_deps.extend(workspace_deps);
    }

    // recursive resolver
    if all_deps.len() < 20 {
        log(LogLevel::Info, "Using recursive resolver as final fallback");
        let mut resolver = DependencyResolver::new();
        if let Ok(recursive_deps) = resolver.resolve_recursive_dependencies(package_json_path, 15) {
            log(
                LogLevel::Info,
                &format!(
                    "Recursive resolver found {} dependencies",
                    recursive_deps.len()
                ),
            );
            all_deps.extend(recursive_deps);
        }
    }

    all_deps
}

/// Get all pnpm detection methods
fn get_pnpm_methods() -> Vec<DependencyDetector> {
    vec![
        pnpm_list_all_recursive,
        pnpm_list_json_depth_infinity,
        pnpm_list_prod_dev,
        pnpm_why_based_detection,
    ]
}

/// Get all yarn detection methods
fn get_yarn_methods() -> Vec<DependencyDetector> {
    vec![
        yarn_list_recursive,
        yarn_list_all_pattern,
        yarn_info_workspaces,
    ]
}

/// Get all npm detection methods
fn get_npm_methods() -> Vec<DependencyDetector> {
    vec![npm_ls_all_json, npm_ls_long_format, npm_list_global_style]
}

// =============================================================================
// PNPM DETECTION METHODS
// =============================================================================

fn pnpm_list_all_recursive(project_root: &Path) -> Result<HashMap<String, String>, String> {
    log(
        LogLevel::Info,
        "Trying: pnpm list --recursive --depth Infinity",
    );

    let output = crate::command::list(
        "pnpm list",
        Command::new("pnpm")
            .args([
                "list",
                "--recursive",
                "--depth",
                "Infinity",
                "--json",
                "--prod",
                "--dev",
            ])
            .current_dir(project_root),
    )
    .map_err(|e| format!("pnpm list recursive failed: {e}"))?;

    parse_pnpm_json_output(&output)
}

fn pnpm_list_json_depth_infinity(project_root: &Path) -> Result<HashMap<String, String>, String> {
    log(LogLevel::Info, "Trying: pnpm list --json --depth Infinity");

    let output = crate::command::list(
        "pnpm list",
        Command::new("pnpm")
            .args(["list", "--json", "--depth", "Infinity"])
            .current_dir(project_root),
    )
    .map_err(|e| format!("pnpm list depth infinity failed: {e}"))?;

    parse_pnpm_json_output(&output)
}

fn pnpm_list_prod_dev(project_root: &Path) -> Result<HashMap<String, String>, String> {
    log(LogLevel::Info, "Trying: pnpm list --prod --dev --long");

    let output = crate::command::list(
        "pnpm list",
        Command::new("pnpm")
            .args(["list", "--prod", "--dev", "--long", "--depth", "999"])
            .current_dir(project_root),
    )
    .map_err(|e| format!("pnpm list prod dev failed: {e}"))?;

    parse_pnpm_text_output(&output)
}

fn pnpm_why_based_detection(project_root: &Path) -> Result<HashMap<String, String>, String> {
    log(LogLevel::Info, "Trying: pnpm-based package discovery");

    let package_json_content = fs::read_to_string(project_root.join("package.json"))
        .map_err(|e| format!("Failed to read package.json: {e}"))?;

    let package_json: Value = serde_json::from_str(&package_json_content)
        .map_err(|e| format!("Failed to parse package.json: {e}"))?;

    let mut all_deps = HashMap::new();

    // Get direct dependencies
    if let Some(deps) = package_json.get("dependencies").and_then(|d| d.as_object()) {
        for (name, _) in deps {
            if let Ok(transitive) = get_pnpm_transitive_deps(project_root, name) {
                all_deps.extend(transitive);
            }
        }
    }

    Ok(all_deps)
}

fn get_pnpm_transitive_deps(
    project_root: &Path,
    package_name: &str,
) -> Result<HashMap<String, String>, String> {
    let output = crate::command::lookup(
        "pnpm why",
        Command::new("pnpm")
            .args(["why", package_name, "--json"])
            .current_dir(project_root),
    )
    .map_err(|e| format!("pnpm why failed: {e}"))?;

    if !output.status.success() {
        return Ok(HashMap::new());
    }

    let stdout_str = String::from_utf8_lossy(&output.stdout);
    let mut deps = HashMap::new();

    if let Ok(json) = serde_json::from_str::<Value>(&stdout_str) {
        extract_deps_from_pnpm_why(&json, &mut deps);
    }

    Ok(deps)
}

// =============================================================================
// YARN DETECTION METHODS
// =============================================================================

fn yarn_list_recursive(project_root: &Path) -> Result<HashMap<String, String>, String> {
    log(LogLevel::Info, "Trying: yarn list --recursive");

    let output = crate::command::list(
        "yarn list",
        Command::new("yarn")
            .args(["list", "--recursive", "--json"])
            .current_dir(project_root),
    )
    .map_err(|e| format!("yarn list recursive failed: {e}"))?;

    parse_yarn_json_output(&output)
}

fn yarn_list_all_pattern(project_root: &Path) -> Result<HashMap<String, String>, String> {
    log(LogLevel::Info, "Trying: yarn list --pattern '*'");

    let output = crate::command::list(
        "yarn list",
        Command::new("yarn")
            .args(["list", "--pattern", "*", "--json"])
            .current_dir(project_root),
    )
    .map_err(|e| format!("yarn list pattern failed: {e}"))?;

    parse_yarn_json_output(&output)
}

fn yarn_info_workspaces(project_root: &Path) -> Result<HashMap<String, String>, String> {
    log(LogLevel::Info, "Trying: yarn workspaces info");

    let output = crate::command::list(
        "yarn workspaces info",
        Command::new("yarn")
            .args(["workspaces", "info", "--json"])
            .current_dir(project_root),
    )
    .map_err(|e| format!("yarn workspaces info failed: {e}"))?;

    parse_yarn_workspaces_output(&output)
}

// =============================================================================
// NPM DETECTION METHODS
// =============================================================================

fn npm_ls_all_json(project_root: &Path) -> Result<HashMap<String, String>, String> {
    log(LogLevel::Info, "Trying: npm ls --all --json");

    #[cfg(windows)]
    const NPM: &str = "npm.cmd";
    #[cfg(not(windows))]
    const NPM: &str = "npm";

    let output = crate::command::list(
        "npm ls",
        Command::new(NPM)
            .args(["ls", "--all", "--json", "--production", "--dev"])
            .current_dir(project_root),
    )
    .map_err(|e| format!("npm ls all failed: {e}"))?;

    parse_npm_json_output(&output)
}

fn npm_ls_long_format(project_root: &Path) -> Result<HashMap<String, String>, String> {
    log(LogLevel::Info, "Trying: npm ls --long --parseable");

    #[cfg(windows)]
    const NPM: &str = "npm.cmd";
    #[cfg(not(windows))]
    const NPM: &str = "npm";

    let output = crate::command::list(
        "npm ls",
        Command::new(NPM)
            .args(["ls", "--long", "--parseable", "--all"])
            .current_dir(project_root),
    )
    .map_err(|e| format!("npm ls long failed: {e}"))?;

    parse_npm_parseable_output(&output)
}

fn npm_list_global_style(project_root: &Path) -> Result<HashMap<String, String>, String> {
    log(LogLevel::Info, "Trying: npm list --global-style");

    #[cfg(windows)]
    const NPM: &str = "npm.cmd";
    #[cfg(not(windows))]
    const NPM: &str = "npm";

    let output = crate::command::list(
        "npm list",
        Command::new(NPM)
            .args(["list", "--global-style", "--depth", "999"])
            .current_dir(project_root),
    )
    .map_err(|e| format!("npm list global-style failed: {e}"))?;

    parse_npm_tree_output(&output)
}

// =============================================================================
// NODE_MODULES SCANNING
// =============================================================================

fn comprehensive_node_modules_scan(project_root: &Path) -> Result<HashMap<String, String>, String> {
    log(LogLevel::Info, "Starting comprehensive node_modules scan");

    let node_modules = project_root.join("node_modules");
    if !node_modules.exists() {
        return Ok(HashMap::new());
    }

    let mut all_packages = HashMap::new();
    let mut visited_paths = HashSet::new();

    scan_with_symlink_resolution(&node_modules, &mut all_packages, &mut visited_paths, 0)?;

    let pnpm_dir = node_modules.join(".pnpm");
    if pnpm_dir.exists() {
        log(
            LogLevel::Info,
            "Found .pnpm directory, scanning pnpm virtual store",
        );
        scan_pnpm_virtual_store(&pnpm_dir, &mut all_packages)?;
    }

    Ok(all_packages)
}

fn scan_with_symlink_resolution(
    dir: &Path,
    packages: &mut HashMap<String, String>,
    visited: &mut HashSet<PathBuf>,
    depth: usize,
) -> Result<(), String> {
    if depth > 25 || visited.contains(&dir.to_path_buf()) {
        return Ok(());
    }

    visited.insert(dir.to_path_buf());

    let entries =
        fs::read_dir(dir).map_err(|e| format!("Failed to read {}: {}", dir.display(), e))?;

    for entry in entries.flatten() {
        let path = entry.path();

        if !path.is_dir() {
            continue;
        }

        let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("");

        if name.starts_with('.') {
            continue;
        }

        if name.starts_with('@') {
            if let Ok(scoped_entries) = fs::read_dir(&path) {
                for scoped_entry in scoped_entries.flatten() {
                    let scoped_path = scoped_entry.path();
                    if scoped_path.is_dir() {
                        let scoped_name = scoped_path
                            .file_name()
                            .and_then(|n| n.to_str())
                            .unwrap_or("");
                        let full_name = format!("{name}/{scoped_name}");

                        if let Some(version) = read_package_version_safe(&scoped_path) {
                            packages.insert(full_name, version);
                        }

                        let nested = scoped_path.join("node_modules");
                        if nested.exists() {
                            scan_with_symlink_resolution(&nested, packages, visited, depth + 1)?;
                        }
                    }
                }
            }
        } else if let Some(version) = read_package_version_safe(&path) {
            packages.insert(name.to_string(), version);

            let nested = path.join("node_modules");
            if nested.exists() {
                scan_with_symlink_resolution(&nested, packages, visited, depth + 1)?;
            }
        }
    }

    Ok(())
}

fn scan_pnpm_virtual_store(
    pnpm_dir: &Path,
    packages: &mut HashMap<String, String>,
) -> Result<(), String> {
    let entries = fs::read_dir(pnpm_dir).map_err(|e| format!("Failed to read .pnpm: {e}"))?;

    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            let dir_name = path.file_name().and_then(|n| n.to_str()).unwrap_or("");

            if let Some((pkg_with_version, _hash)) = dir_name.split_once('_') {
                if let Some((pkg_name, version)) = pkg_with_version.rsplit_once('@') {
                    let clean_name =
                        if pkg_name.starts_with('@') && pkg_name.matches('@').count() == 2 {
                            if let Some(at_pos) = pkg_name[1..].find('@') {
                                format!("@{}", &pkg_name[at_pos + 2..])
                            } else {
                                pkg_name.to_string()
                            }
                        } else {
                            pkg_name.to_string()
                        };

                    packages.insert(clean_name, version.to_string());

                    let inner_node_modules = path.join("node_modules");
                    if inner_node_modules.exists() {
                        let mut visited = HashSet::new();
                        let _ = scan_with_symlink_resolution(
                            &inner_node_modules,
                            packages,
                            &mut visited,
                            0,
                        );
                    }
                }
            }
        }
    }

    Ok(())
}

// =============================================================================
// LOCKFILE PARSING
// =============================================================================

fn parse_lockfiles(project_root: &Path) -> Result<HashMap<String, String>, String> {
    let mut deps = HashMap::new();

    // Parse pnpm-lock.yaml
    if let Some(pnpm_deps) = parse_pnpm_lockfile(project_root) {
        deps.extend(pnpm_deps);
    }

    // Parse yarn.lock
    if let Some(yarn_deps) = parse_yarn_lockfile(project_root) {
        deps.extend(yarn_deps);
    }

    // Parse package-lock.json
    if let Some(npm_deps) = parse_npm_lockfile(project_root) {
        deps.extend(npm_deps);
    }

    Ok(deps)
}

fn parse_pnpm_lockfile(project_root: &Path) -> Option<HashMap<String, String>> {
    let lockfile_path = project_root.join("pnpm-lock.yaml");
    if !lockfile_path.exists() {
        return None;
    }

    log(LogLevel::Info, "Parsing pnpm-lock.yaml");
    let packages = read_pnpm_lockfile(project_root)
        .inspect_err(|e| {
            log(
                LogLevel::Warn,
                &format!("Could not read pnpm-lock.yaml: {e}"),
            )
        })
        .ok()?;
    log(
        LogLevel::Info,
        &format!("Parsed {} dependencies from pnpm-lock.yaml", packages.len()),
    );
    Some(packages.into_iter().collect())
}

/// The project's own document of `pnpm-lock.yaml`.
fn load_pnpm_lockfile(project_root: &Path) -> Result<serde_yaml::Value, String> {
    let content = fs::read_to_string(project_root.join("pnpm-lock.yaml"))
        .map_err(|e| format!("failed to read: {e}"))?;
    // Recent pnpm releases write the lockfile of the pnpm version a project pins as a first YAML
    // document, then the project's own as the last; the last one is the answer.
    let mut lockfile = None;
    for document in serde_yaml::Deserializer::from_str(&content) {
        lockfile = Some(
            serde_yaml::Value::deserialize(document).map_err(|e| format!("not valid YAML: {e}"))?,
        );
    }
    lockfile.ok_or_else(|| "not valid YAML: empty file".to_string())
}

/// Map from dep name -> set of pnpm workspace members that declare it.
///
/// pnpm keeps its workspace in `pnpm-workspace.yaml` rather than in `package.json`, and the
/// lockfile's `importers` map already records each member's direct dependencies, keyed by the
/// member's path. A lockfile with a single importer is not a workspace, so it gives an empty map,
/// as a package.json without `workspaces` does for npm.
fn build_pnpm_workspace_attribution(
    project_root: &Path,
) -> HashMap<String, std::collections::BTreeSet<String>> {
    let mut attribution: HashMap<String, std::collections::BTreeSet<String>> = HashMap::new();

    let Ok(lockfile) = load_pnpm_lockfile(project_root) else {
        return attribution;
    };
    let Some(importers) = lockfile
        .get("importers")
        .and_then(serde_yaml::Value::as_mapping)
    else {
        return attribution;
    };
    if importers.len() < 2 {
        return attribution;
    }

    log(LogLevel::Info, "Building pnpm workspace attribution map");

    for (path, importer) in importers {
        let Some(path) = path.as_str() else {
            continue;
        };
        let member_name = pnpm_importer_name(project_root, path);
        for key in ["dependencies", "devDependencies", "optionalDependencies"] {
            if let Some(deps) = importer.get(key).and_then(serde_yaml::Value::as_mapping) {
                for dep_name in deps.keys().filter_map(serde_yaml::Value::as_str) {
                    attribution
                        .entry(dep_name.to_string())
                        .or_default()
                        .insert(member_name.clone());
                }
            }
        }
    }

    attribution
}

/// A pnpm importer's name: its package.json `name`, else its directory name (`root` for `.`).
fn pnpm_importer_name(project_root: &Path, importer_path: &str) -> String {
    let dir = project_root.join(importer_path);
    let declared = fs::read_to_string(dir.join("package.json"))
        .ok()
        .and_then(|content| serde_json::from_str::<Value>(&content).ok())
        .and_then(|json| json.get("name")?.as_str().map(String::from));
    declared.unwrap_or_else(|| {
        Path::new(importer_path)
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("root")
            .to_string()
    })
}

/// Every package `pnpm-lock.yaml` says is installed, as sorted, distinct `(name, version)` pairs.
///
/// Read as YAML rather than line by line: keys are quoted when they start with `@`, and the shape
/// of the `packages` map changed twice. What is read is its keys, which is where every lockfile
/// version records name and version, and never the `importers` or top level `dependencies` maps,
/// which describe what a project asked for rather than what was installed. Workspace members
/// linked with `link:` are never in `packages`, so they are not reported as dependencies.
fn read_pnpm_lockfile(project_root: &Path) -> Result<Vec<(String, String)>, String> {
    let lockfile = load_pnpm_lockfile(project_root).inspect_err(|e| {
        crate::unreadable::record(&project_root.join("pnpm-lock.yaml"), e);
    })?;

    let grammar = PnpmKeyGrammar::for_lockfile_version(lockfile.get("lockfileVersion"));

    let Some(packages) = lockfile.get("packages") else {
        return Ok(Vec::new());
    };
    let packages = packages.as_mapping().ok_or("`packages` is not a map")?;

    let mut installed = std::collections::BTreeSet::new();
    for (key, entry) in packages {
        let Some(key) = key.as_str() else {
            continue;
        };
        match pnpm_package_identity(key, entry, grammar) {
            Some(identity) => {
                installed.insert(identity);
            }
            None => log(
                LogLevel::Warn,
                &format!("Skipping pnpm-lock.yaml package key {key:?}: no name and version in it"),
            ),
        }
    }
    Ok(installed.into_iter().collect())
}

/// How a `packages` key spells a name and version.
#[derive(Debug, Clone, Copy, PartialEq)]
enum PnpmKeyGrammar {
    /// Lockfile 5.x and older: `/name/1.0.0`, `/@scope/name/1.0.0`, peers after `_`.
    Slash,
    /// Lockfile 6.0 (leading `/`) and 9.0 (none): `name@1.0.0`, peers in parentheses.
    At,
}

impl PnpmKeyGrammar {
    fn for_lockfile_version(version: Option<&serde_yaml::Value>) -> Self {
        // 5.4 is written unquoted and reads as a number, 6.0 and 9.0 are quoted strings.
        let major = match version {
            Some(serde_yaml::Value::Number(n)) => n.as_f64().map(|v| v as u64),
            Some(serde_yaml::Value::String(s)) => s.split('.').next().and_then(|m| m.parse().ok()),
            _ => None,
        };
        match major {
            Some(major) if major < 6 => PnpmKeyGrammar::Slash,
            _ => PnpmKeyGrammar::At,
        }
    }
}

/// The name and version one `packages` entry installs.
///
/// A package that did not come from the registry (a tarball, a git repository, a local directory)
/// has a key that is a location rather than a name, and its entry carries the real `name` and
/// `version`; those fields win over anything parsed out of the key.
fn pnpm_package_identity(
    key: &str,
    entry: &serde_yaml::Value,
    grammar: PnpmKeyGrammar,
) -> Option<(String, String)> {
    let field = |name: &str| {
        entry
            .get(name)
            .and_then(serde_yaml::Value::as_str)
            .map(str::trim)
            .filter(|value| !value.is_empty())
    };

    let parsed = parse_pnpm_package_key(key, grammar);
    let name = field("name").or(parsed.map(|(name, _)| name))?;
    let version = field("version").or(parsed.map(|(_, version)| version))?;
    if name.contains(char::is_whitespace) {
        return None;
    }
    Some((name.to_string(), version.to_string()))
}

/// Split a `packages` key into name and version, peer dependency suffixes dropped.
fn parse_pnpm_package_key(key: &str, grammar: PnpmKeyGrammar) -> Option<(&str, &str)> {
    let key = key.strip_prefix('/').unwrap_or(key);
    let (name, version) = match grammar {
        PnpmKeyGrammar::Slash => {
            let without_peers = key.split('_').next().unwrap_or(key);
            let without_peers = without_peers.split('(').next().unwrap_or(without_peers);
            without_peers.rsplit_once('/')?
        }
        PnpmKeyGrammar::At => {
            // The separator is the first `@` after the scope's own. Splitting at the last one
            // instead would cut a tarball URL or a peer suffix in half.
            let separator = key
                .char_indices()
                .skip(1)
                .find(|&(_, c)| c == '@')
                .map(|(index, _)| index)?;
            let (name, version) = (&key[..separator], &key[separator + 1..]);
            (name, version.split('(').next().unwrap_or(version))
        }
    };
    if name.is_empty() || version.is_empty() {
        return None;
    }
    Some((name, version))
}

fn parse_yarn_lockfile(project_root: &Path) -> Option<HashMap<String, String>> {
    let lockfile_path = project_root.join("yarn.lock");
    if !lockfile_path.exists() {
        return None;
    }

    log(LogLevel::Info, "Parsing yarn.lock");
    crate::unreadable::check(&lockfile_path);

    if let Ok(content) = fs::read_to_string(&lockfile_path) {
        let mut deps = HashMap::new();
        let mut current_package = None;

        for line in content.lines() {
            let trimmed = line.trim();

            if !trimmed.is_empty()
                && !trimmed.starts_with(' ')
                && trimmed.contains('@')
                && trimmed.ends_with(':')
            {
                let package_line = trimmed.trim_end_matches(':');
                if let Some((name, _range)) = package_line.split_once('@') {
                    current_package = Some(name.trim_matches('"').to_string());
                }
            }

            if let Some(version_line) = trimmed.strip_prefix("version ") {
                if let Some(ref pkg_name) = current_package {
                    let version = version_line.trim_matches('"');
                    deps.insert(pkg_name.clone(), version.to_string());
                    current_package = None;
                }
            }
        }

        log(
            LogLevel::Info,
            &format!("Parsed {} dependencies from yarn.lock", deps.len()),
        );
        Some(deps)
    } else {
        None
    }
}

fn parse_npm_lockfile(project_root: &Path) -> Option<HashMap<String, String>> {
    let lockfile_path = project_root.join("package-lock.json");
    if !lockfile_path.exists() {
        return None;
    }

    log(LogLevel::Info, "Parsing package-lock.json");

    if let Ok(content) = fs::read_to_string(&lockfile_path) {
        if let Ok(json) = serde_json::from_str::<Value>(&content) {
            let mut deps = HashMap::new();

            if let Some(packages) = json.get("packages").and_then(|p| p.as_object()) {
                for (path, info) in packages {
                    if !path.is_empty() && !path.starts_with("node_modules/") {
                        continue;
                    }

                    if let Some(name) = info.get("name").and_then(|n| n.as_str()) {
                        if let Some(version) = info.get("version").and_then(|v| v.as_str()) {
                            deps.insert(name.to_string(), version.to_string());
                        }
                    }
                }
            }

            log(
                LogLevel::Info,
                &format!("Parsed {} dependencies from package-lock.json", deps.len()),
            );
            Some(deps)
        } else {
            crate::unreadable::check(&lockfile_path);
            None
        }
    } else {
        crate::unreadable::check(&lockfile_path);
        None
    }
}

// =============================================================================
// WORKSPACE DETECTION
// =============================================================================

fn detect_workspace_dependencies(
    project_root: &Path,
    package_json_path: &str,
) -> Result<HashMap<String, String>, String> {
    let mut workspace_deps = HashMap::new();

    if let Ok(content) = fs::read_to_string(package_json_path) {
        if let Ok(json) = serde_json::from_str::<Value>(&content) {
            if let Some(workspaces) = json.get("workspaces") {
                log(LogLevel::Info, "Detected workspace configuration");

                let workspace_patterns = if let Some(array) = workspaces.as_array() {
                    array.iter().filter_map(|v| v.as_str()).collect::<Vec<_>>()
                } else if let Some(obj) = workspaces.as_object() {
                    if let Some(packages) = obj.get("packages").and_then(|p| p.as_array()) {
                        packages
                            .iter()
                            .filter_map(|v| v.as_str())
                            .collect::<Vec<_>>()
                    } else {
                        vec![]
                    }
                } else {
                    vec![]
                };

                for pattern in workspace_patterns {
                    if let Ok(workspace_deps_found) = scan_workspace_pattern(project_root, pattern)
                    {
                        workspace_deps.extend(workspace_deps_found);
                    }
                }
            }
        }
    }

    Ok(workspace_deps)
}

fn scan_workspace_pattern(
    project_root: &Path,
    pattern: &str,
) -> Result<HashMap<String, String>, String> {
    let mut deps = HashMap::new();

    // A workspace list may name the root itself (`"workspaces": [".", "streaming"]`). The root is
    // what the caller is already analysing, and analysing it again from here never ends.
    let is_root = |path: &Path| match (path.canonicalize(), project_root.canonicalize()) {
        (Ok(path), Ok(root)) => path == root,
        _ => path == project_root,
    };

    let pattern_path = if let Some(stripped) = pattern.strip_suffix("/*") {
        project_root.join(stripped)
    } else {
        project_root.join(pattern)
    };

    if pattern_path.exists() && pattern_path.is_dir() && !is_root(&pattern_path) {
        if pattern.ends_with("/*") {
            if let Ok(entries) = fs::read_dir(&pattern_path) {
                for entry in entries.flatten() {
                    let workspace_path = entry.path();
                    if workspace_path.is_dir() && !is_root(&workspace_path) {
                        let workspace_package_json = workspace_path.join("package.json");
                        if workspace_package_json.exists() {
                            let workspace_deps_found = try_all_dependency_detection_methods(
                                &workspace_path,
                                workspace_package_json.to_str().unwrap_or(""),
                            );
                            deps.extend(workspace_deps_found);
                        }
                    }
                }
            }
        } else {
            let workspace_package_json = pattern_path.join("package.json");
            if workspace_package_json.exists() {
                let workspace_deps_found = try_all_dependency_detection_methods(
                    &pattern_path,
                    workspace_package_json.to_str().unwrap_or(""),
                );
                deps.extend(workspace_deps_found);
            }
        }
    }

    Ok(deps)
}

// =============================================================================
// PARSER HELPER FUNCTIONS
// =============================================================================

fn parse_pnpm_json_output(
    output: &std::process::Output,
) -> Result<HashMap<String, String>, String> {
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(format!("pnpm command failed: {stderr}"));
    }

    let stdout_str = String::from_utf8_lossy(&output.stdout);
    let mut dependencies = HashMap::new();

    if let Ok(json) = serde_json::from_str::<Value>(&stdout_str) {
        extract_dependencies_from_json(&json, &mut dependencies);
    }

    Ok(dependencies)
}

fn parse_pnpm_text_output(
    output: &std::process::Output,
) -> Result<HashMap<String, String>, String> {
    let stdout_str = String::from_utf8_lossy(&output.stdout);
    let mut dependencies = HashMap::new();

    for line in stdout_str.lines() {
        if let Some((name, version)) = parse_dependency_line(line) {
            dependencies.insert(name, version);
        }
    }

    Ok(dependencies)
}

fn parse_yarn_json_output(
    output: &std::process::Output,
) -> Result<HashMap<String, String>, String> {
    if !output.status.success() {
        return Err("yarn command failed".to_string());
    }

    let stdout_str = String::from_utf8_lossy(&output.stdout);
    let mut dependencies = HashMap::new();

    for line in stdout_str.lines() {
        if let Ok(json) = serde_json::from_str::<Value>(line) {
            if json.get("type").and_then(|t| t.as_str()) == Some("tree") {
                if let Some(data) = json.get("data") {
                    extract_dependencies_from_json(data, &mut dependencies);
                }
            }
        }
    }

    Ok(dependencies)
}

fn parse_yarn_workspaces_output(
    output: &std::process::Output,
) -> Result<HashMap<String, String>, String> {
    if !output.status.success() {
        return Err("yarn workspaces command failed".to_string());
    }

    let stdout_str = String::from_utf8_lossy(&output.stdout);
    let dependencies = HashMap::new();

    if let Ok(json) = serde_json::from_str::<Value>(&stdout_str) {
        if let Some(workspaces) = json.as_object() {
            for (_workspace_name, workspace_info) in workspaces {
                if let Some(location) = workspace_info.get("location").and_then(|l| l.as_str()) {
                    log(LogLevel::Info, &format!("Found workspace at: {location}"));
                }
            }
        }
    }

    Ok(dependencies)
}

fn parse_npm_json_output(output: &std::process::Output) -> Result<HashMap<String, String>, String> {
    let stdout_str = String::from_utf8_lossy(&output.stdout);

    if !output.status.success() {
        log(
            LogLevel::Warn,
            &format!(
                "npm command had non-zero exit: {}",
                String::from_utf8_lossy(&output.stderr)
            ),
        );
    }

    let mut dependencies = HashMap::new();

    if let Ok(json) = serde_json::from_str::<Value>(&stdout_str) {
        extract_dependencies_from_json(&json, &mut dependencies);
    }

    Ok(dependencies)
}

fn parse_npm_parseable_output(
    output: &std::process::Output,
) -> Result<HashMap<String, String>, String> {
    let stdout_str = String::from_utf8_lossy(&output.stdout);
    let mut dependencies = HashMap::new();

    for line in stdout_str.lines() {
        if line.contains("node_modules") {
            if let Some(package_path) = line.split("node_modules/").last() {
                let parts: Vec<&str> = package_path.split('/').collect();
                let package_name = if parts[0].starts_with('@') && parts.len() > 1 {
                    format!("{}/{}", parts[0], parts[1])
                } else {
                    parts[0].to_string()
                };

                if let Some(version) = read_package_version_from_path(line) {
                    dependencies.insert(package_name, version);
                }
            }
        }
    }

    Ok(dependencies)
}

fn parse_npm_tree_output(output: &std::process::Output) -> Result<HashMap<String, String>, String> {
    let stdout_str = String::from_utf8_lossy(&output.stdout);
    let mut dependencies = HashMap::new();

    for line in stdout_str.lines() {
        if let Some((name, version)) = parse_dependency_line(line) {
            dependencies.insert(name, version);
        }
    }

    Ok(dependencies)
}

fn extract_dependencies_from_json(json: &Value, dependencies: &mut HashMap<String, String>) {
    if let Some(deps) = json.get("dependencies").and_then(|d| d.as_object()) {
        extract_deps_recursive(deps, dependencies);
    }

    // pnpm structure
    if let Some(projects) = json.as_array() {
        for project in projects {
            if let Some(deps) = project.get("dependencies").and_then(|d| d.as_object()) {
                extract_deps_recursive(deps, dependencies);
            }
            if let Some(dev_deps) = project.get("devDependencies").and_then(|d| d.as_object()) {
                extract_deps_recursive(dev_deps, dependencies);
            }
        }
    }

    // Yarn tree structure
    if let Some(trees) = json.get("trees").and_then(|t| t.as_array()) {
        for tree in trees {
            if let Some(name) = tree.get("name").and_then(|n| n.as_str()) {
                if let Some((pkg_name, version)) = name.rsplit_once('@') {
                    dependencies.insert(pkg_name.to_string(), version.to_string());
                }
            }
        }
    }
}

fn extract_deps_recursive(
    deps: &serde_json::Map<String, Value>,
    all_deps: &mut HashMap<String, String>,
) {
    for (name, dep_info) in deps {
        if let Some(version) = dep_info.get("version").and_then(|v| v.as_str()) {
            all_deps.insert(name.clone(), version.to_string());
        }

        // Recursive extract nested dependencies
        if let Some(nested_deps) = dep_info.get("dependencies").and_then(|d| d.as_object()) {
            extract_deps_recursive(nested_deps, all_deps);
        }
    }
}

fn extract_deps_from_pnpm_why(json: &Value, deps: &mut HashMap<String, String>) {
    if let Some(dependents) = json.get("dependents").and_then(|d| d.as_array()) {
        for dependent in dependents {
            if let Some(from) = dependent.get("from").and_then(|f| f.as_str()) {
                if let Some((name, version)) = from.rsplit_once('@') {
                    deps.insert(name.to_string(), version.to_string());
                }
            }
        }
    }
}

fn parse_dependency_line(line: &str) -> Option<(String, String)> {
    let trimmed = line.trim();

    // Handle tree output like "├── package@1.0.0" or "└── package@1.0.0"
    let clean_line = trimmed
        .trim_start_matches("├── ")
        .trim_start_matches("└── ")
        .trim_start_matches("│   ")
        .trim_start_matches("    ");

    // `npm list` marks a dependency that is not installed as "UNMET DEPENDENCY name@spec". It is
    // not an installed package, and "UNMET DEPENDENCY name" is not its name.
    if clean_line.starts_with("UNMET ") {
        return None;
    }

    if let Some(at_pos) = clean_line.rfind('@') {
        let name_part = &clean_line[..at_pos];
        let version_part = &clean_line[at_pos + 1..];

        if version_part
            .chars()
            .next()
            .is_some_and(|c| c.is_ascii_digit())
        {
            return Some((name_part.to_string(), version_part.to_string()));
        }
    }

    None
}

fn read_package_version_safe(package_dir: &Path) -> Option<String> {
    let package_json_path = package_dir.join("package.json");

    match fs::read_to_string(&package_json_path) {
        Ok(content) => match serde_json::from_str::<Value>(&content) {
            Ok(json) => json
                .get("version")
                .and_then(|v| v.as_str())
                .map(String::from),
            Err(_) => None,
        },
        Err(_) => None,
    }
}

fn read_package_version_from_path(path: &str) -> Option<String> {
    let path_buf = PathBuf::from(path);
    read_package_version_safe(&path_buf)
}

// =============================================================================
// LICENSE DETECTION
// =============================================================================

/// What a package nothing could answer for reads as. `licenses::is_unresolved_license` matches it.
const UNKNOWN_LICENSE: &str = "Unknown (failed to retrieve)";

fn get_license_for_package(
    project_root: &Path,
    npm_config: Option<&HashMap<String, String>>,
    name: &str,
    version: &str,
    no_local: bool,
) -> String {
    #[cfg(windows)]
    const NPM: &str = "npm.cmd";
    #[cfg(not(windows))]
    const NPM: &str = "npm";

    // The version specific store entry first, so a second installed version is not answered for
    // by whichever one was hoisted.
    let mut result = get_license_from_pnpm_metadata(project_root, name, version)
        .or_else(|| get_license_from_package_json(project_root, name, version));

    if result.is_none() && !no_local {
        result = get_license_from_local_license_file(project_root, name);
    }

    if let Some(license) = result {
        return license;
    }

    // One request per package beats one Node process per package, so the registry answers first
    // when `npm config` could tell us which registry npm would use. Without a config, `npm view`
    // goes first and the public registry is asked last, as it always was.
    let Some(config) = npm_config else {
        log(
            LogLevel::Info,
            "Could not read the npm registry configuration; asking npm view first",
        );
        if let Some(license) = get_license_from_npm_view(project_root, NPM, name, version) {
            return license;
        }
        log(
            LogLevel::Info,
            "npm view could not answer; asking the public npm registry",
        );
        return match license_from_registry(DEFAULT_NPM_REGISTRY, name, version) {
            RegistryAnswer::License(license) => license,
            RegistryAnswer::NoLicense | RegistryAnswer::Unavailable => UNKNOWN_LICENSE.to_string(),
        };
    };
    match license_from_registry(&registry_from_config(config, name), name, version) {
        RegistryAnswer::License(license) => license,
        // A version that states an empty license has said what it has, and `npm view` reads the
        // same document, so a process cannot answer differently.
        RegistryAnswer::NoLicense => UNKNOWN_LICENSE.to_string(),
        RegistryAnswer::Unavailable => get_license_from_npm_view(project_root, NPM, name, version)
            .unwrap_or_else(|| UNKNOWN_LICENSE.to_string()),
    }
}

fn get_license_from_package_json(
    project_root: &Path,
    package_name: &str,
    _version: &str,
) -> Option<String> {
    let possible_paths = vec![
        if package_name.starts_with('@') {
            let parts: Vec<&str> = package_name.splitn(2, '/').collect();
            if parts.len() == 2 {
                Some(
                    project_root
                        .join("node_modules")
                        .join(parts[0])
                        .join(parts[1])
                        .join("package.json"),
                )
            } else {
                None
            }
        } else {
            Some(
                project_root
                    .join("node_modules")
                    .join(package_name)
                    .join("package.json"),
            )
        },
        if package_name.starts_with('@') {
            let parts: Vec<&str> = package_name.splitn(2, '/').collect();
            if parts.len() == 2 {
                Some(
                    project_root
                        .join("node_modules")
                        .join(".pnpm")
                        .join("node_modules")
                        .join(parts[0])
                        .join(parts[1])
                        .join("package.json"),
                )
            } else {
                None
            }
        } else {
            Some(
                project_root
                    .join("node_modules")
                    .join(".pnpm")
                    .join("node_modules")
                    .join(package_name)
                    .join("package.json"),
            )
        },
    ];

    for package_path in possible_paths.into_iter().flatten() {
        if let Ok(content) = fs::read_to_string(&package_path) {
            if let Ok(json) = serde_json::from_str::<Value>(&content) {
                if let Some(license) = json.get("license").and_then(|l| l.as_str()) {
                    if !license.is_empty() && license != "UNLICENSED" {
                        log(
                            LogLevel::Info,
                            &format!("Found license in package.json for {package_name}: {license}"),
                        );
                        return Some(license.to_string());
                    }
                }

                if let Some(licenses) = json.get("licenses").and_then(|l| l.as_array()) {
                    if let Some(first_license) = licenses.first() {
                        if let Some(license_type) =
                            first_license.get("type").and_then(|t| t.as_str())
                        {
                            log(
                                LogLevel::Info,
                                &format!(
                                    "Found license in licenses array for {package_name}: {license_type}"
                                ),
                            );
                            return Some(license_type.to_string());
                        }
                    }
                }
            }
        }
    }

    None
}

fn get_license_from_npm_view(
    project_root: &Path,
    npm_cmd: &str,
    package_name: &str,
    version: &str,
) -> Option<String> {
    let clean_version = clean_version_string(version);
    let package_spec = if clean_version == "latest" || clean_version.is_empty() {
        package_name.to_string()
    } else {
        format!("{package_name}@{clean_version}")
    };

    log(
        LogLevel::Info,
        &format!("Trying npm view for: {package_spec}"),
    );

    // Only the authoritative answer for a registry that wants credentials if it reads the same
    // `.npmrc` the registry was picked from, so it runs in the project and not in feluda's cwd.
    let output = crate::command::lookup(
        "npm view",
        Command::new(npm_cmd)
            .arg("view")
            .arg(&package_spec)
            .arg("license")
            .arg("--json")
            .current_dir(project_root),
    )
    .ok()?;

    if !output.status.success() {
        return None;
    }

    license_from_npm_view_output(&String::from_utf8_lossy(&output.stdout))
}

/// Read the license out of `npm view <spec> license --json`.
///
/// A spec that matches one version prints a string. A range such as `wrappy@1` prints an array
/// with one entry per matching version, oldest first, so the last entry is the version npm would
/// install. Legacy packages state `{ "type": "MIT" }`. JSON that is none of these is never kept as
/// license text.
fn license_from_npm_view_output(output: &str) -> Option<String> {
    fn license_of(value: &Value) -> Option<String> {
        match value {
            Value::String(s) => Some(s.clone()),
            Value::Object(map) => map.get("type").and_then(Value::as_str).map(str::to_owned),
            Value::Array(entries) => entries.iter().rev().find_map(license_of),
            _ => None,
        }
    }

    let license = match serde_json::from_str::<Value>(output) {
        Ok(json) => license_of(&json)?,
        Err(_) => {
            let text = output.trim().trim_matches('"');
            if text.starts_with('[') || text.starts_with('{') {
                return None;
            }
            text.to_string()
        }
    };
    let license = license.trim();
    if license.is_empty() || license == "undefined" {
        None
    } else {
        Some(license.to_string())
    }
}

/// The registry answer for a package with no project tree behind it (`--sbom-input`).
///
/// The public registry, never the user's `.npmrc`: an SBOM names packages, not a registry, so
/// reading the user's config would make the same document answer differently on two machines, and
/// on any machine that has run `npm login` (a token for the public registry is in `~/.npmrc` today)
/// every npm component would stop being answered at all.
pub(crate) fn get_license_from_npm_registry_api(
    package_name: &str,
    version: &str,
) -> Option<String> {
    let registry = registry_from_config(&HashMap::new(), package_name);
    license_from_npm_registry_api_at(&registry, package_name, version)
}

fn license_from_npm_registry_api_at(
    registry: &str,
    package_name: &str,
    version: &str,
) -> Option<String> {
    match license_from_registry(registry, package_name, version) {
        RegistryAnswer::License(license) => Some(license),
        RegistryAnswer::NoLicense | RegistryAnswer::Unavailable => None,
    }
}

/// The default npm registry, used when the npm config names no other one.
const DEFAULT_NPM_REGISTRY: &str = "https://registry.npmjs.org";

/// What a registry answered.
///
/// `NoLicense` and `Unavailable` are kept apart because they decide whether `npm view` is worth a
/// process: a version that names an empty license has said what it has, while a version this could
/// not read is a question `npm view` can still answer.
enum RegistryAnswer {
    License(String),
    NoLicense,
    Unavailable,
}

/// Registries that answered 401 or 403 in this run.
///
/// feluda sends no credentials, so their packages go to `npm view`, which sends them. Decided from
/// the answer rather than from the `.npmrc`: a token for the public registry sits in `~/.npmrc` on
/// every machine that has run `npm login`, and taking its presence as "this registry needs it"
/// would send every package of every scan back to one process per package. So the first package
/// from such a registry costs one request that is refused, and the rest of the run is spared it.
static DENIED_REGISTRIES: LazyLock<Mutex<HashSet<String>>> = LazyLock::new(Default::default);

fn registry_denied(registry: &str) -> bool {
    DENIED_REGISTRIES
        .lock()
        .is_ok_and(|denied| denied.contains(registry))
}

fn deny_registry(registry: &str) -> bool {
    DENIED_REGISTRIES
        .lock()
        .is_ok_and(|mut denied| denied.insert(registry.to_string()))
}

fn license_from_registry(registry: &str, package_name: &str, version: &str) -> RegistryAnswer {
    if registry_denied(registry) {
        log(
            LogLevel::Info,
            &format!(
                "{} refused a request earlier in this run; asking npm view, which sends the credentials feluda does not",
                redact(registry)
            ),
        );
        return RegistryAnswer::Unavailable;
    }

    // An exact version is asked for on its own endpoint: 4.8 KB instead of the 11 MB packument
    // measured on `@types/node`, and a version the packument no longer lists cannot be answered
    // for by a neighbouring one.
    let spec = version.trim();
    if Version::parse(spec).is_ok() {
        let Some(document) = registry_json(registry, &[package_name, spec]) else {
            return RegistryAnswer::Unavailable;
        };
        return answer_from_version(&document, package_name, spec);
    }

    let Some(packument) = registry_json(registry, &[package_name]) else {
        return RegistryAnswer::Unavailable;
    };
    let Some(resolved) = resolve_packument_version(&packument, version) else {
        log(
            LogLevel::Info,
            &format!(
                "No version of {package_name} in {} matches {version}",
                redact(registry)
            ),
        );
        return RegistryAnswer::Unavailable;
    };
    let Some(entry) = packument
        .get("versions")
        .and_then(|versions| versions.get(&resolved))
    else {
        return RegistryAnswer::Unavailable;
    };
    answer_from_version(entry, package_name, &resolved)
}

/// One document from `registry`, counted, as JSON. `None` is every way it can fail: a transport
/// error, a status that is not a success, an answer that is not JSON.
fn registry_json(registry: &str, segments: &[&str]) -> Option<Value> {
    let url = registry_url(registry, segments)?;
    let asked = redact(url.as_str());
    log(LogLevel::Info, &format!("Asking {asked} for a license"));

    let response = match crate::http_stats::get_json(url.as_str()) {
        Ok(response) => response,
        Err(err) => {
            log_error(&format!("Registry request to {asked} failed"), &err);
            return None;
        }
    };
    let status = response.status();
    if matches!(status.as_u16(), 401 | 403) {
        if deny_registry(registry) {
            log(
                LogLevel::Info,
                &format!(
                    "{asked} answered {status}; asking npm view for this registry for the rest of the run"
                ),
            );
        }
        return None;
    }
    if !status.is_success() {
        log(LogLevel::Warn, &format!("{asked} answered {status}"));
        return None;
    }
    match response.json() {
        Ok(json) => Some(json),
        Err(err) => {
            log_error(&format!("Could not read the answer from {asked}"), &err);
            None
        }
    }
}

/// The URL of one registry document. A package segment carries its own `/` percent encoded by the
/// URL rather than by hand, so a name holding `%`, `?` or `#` stays one path segment.
fn registry_url(registry: &str, segments: &[&str]) -> Option<reqwest::Url> {
    let mut url = reqwest::Url::parse(&format!("{registry}/")).ok()?;
    url.path_segments_mut()
        .ok()?
        .pop_if_empty()
        .extend(segments);
    Some(url)
}

/// A URL without its userinfo, for a log line: `https://user:token@npm.corp/` logs as
/// `https://npm.corp/`.
fn redact(url: &str) -> String {
    let Ok(parsed) = reqwest::Url::parse(url) else {
        return url.to_string();
    };
    if parsed.username().is_empty() && parsed.password().is_none() {
        return url.to_string();
    }
    format!("{}{}", parsed.origin().ascii_serialization(), parsed.path())
}

/// What one version states. An entry with neither `license` nor `licenses` states nothing feluda can
/// read — the abbreviated metadata npm asks for carries no license at all — so `npm view` is asked;
/// only a key that is there and empty is a package saying it has no license. A field that is there
/// but unreadable as a license (`null`, a number, `{}`, an empty list) answers no license too: both
/// readers read the same document, so `npm view` cannot answer anything else for it.
fn answer_from_version(entry: &Value, package_name: &str, resolved: &str) -> RegistryAnswer {
    if entry.get("license").is_none() && entry.get("licenses").is_none() {
        log(
            LogLevel::Info,
            &format!("{package_name} {resolved} states no license field; asking npm view"),
        );
        return RegistryAnswer::Unavailable;
    }
    match license_from_packument_version(entry) {
        Some(license) => {
            log(
                LogLevel::Info,
                &format!("Found license via registry API for {package_name} {resolved}: {license}"),
            );
            RegistryAnswer::License(license)
        }
        None => {
            log(
                LogLevel::Info,
                &format!("{package_name} {resolved} states an empty license"),
            );
            RegistryAnswer::NoLicense
        }
    }
}

/// The version npm would install for `spec`: a dist tag's version, an exact version, else the
/// newest version a semver range matches.
fn resolve_packument_version(packument: &Value, spec: &str) -> Option<String> {
    let versions = packument.get("versions")?.as_object()?;
    let spec = spec.trim();
    if spec.is_empty() {
        return latest_version(packument, versions);
    }
    if let Some(tagged) = dist_tag_version(packument, spec, versions) {
        return Some(tagged);
    }
    if versions.contains_key(spec) {
        return Some(spec.to_string());
    }
    if let Some(newest) = newest_matching(versions, spec) {
        return Some(newest);
    }
    // `clean_version_string` reduces the specs cargo's range parser rejects (`>=1.0.0 <2.0.0`) to a
    // single version, which is the version `npm view` is asked about too.
    let cleaned = clean_version_string(spec);
    (cleaned != spec && versions.contains_key(&cleaned)).then_some(cleaned)
}

fn latest_version(packument: &Value, versions: &Map<String, Value>) -> Option<String> {
    dist_tag_version(packument, "latest", versions).or_else(|| newest_matching(versions, "*"))
}

fn dist_tag_version(packument: &Value, tag: &str, versions: &Map<String, Value>) -> Option<String> {
    let tagged = packument.get("dist-tags")?.get(tag)?.as_str()?;
    versions.contains_key(tagged).then(|| tagged.to_string())
}

fn newest_matching(versions: &Map<String, Value>, spec: &str) -> Option<String> {
    let req = npm_version_req(spec)?;
    versions
        .keys()
        .filter_map(|version| Some((Version::parse(version).ok()?, version)))
        .filter(|(parsed, _)| req.matches(parsed))
        .max_by(|a, b| a.0.cmp(&b.0))
        .map(|(_, version)| version.clone())
}

/// The range npm reads `spec` as. The two differ on a bare version: npm's `1.2` is `1.2.x` and its
/// `1` is `1.x`, which are cargo's `~1.2` and `~1`; and `semver` reads a full version as `^`, so
/// `1.3.0` is spelled `=1.3.0` or it would match `1.3.1` with nothing in the report saying so.
fn npm_version_req(spec: &str) -> Option<VersionReq> {
    let bare = spec.split('.').count() < 3
        && spec.starts_with(|c: char| c.is_ascii_digit())
        && spec.chars().all(|c| c.is_ascii_digit() || c == '.');
    let req = if Version::parse(spec).is_ok() {
        format!("={spec}")
    } else if bare {
        format!("~{spec}")
    } else {
        spec.to_string()
    };
    VersionReq::parse(&req).ok()
}

/// The license one version of a packument, or a version document, states: `license`, a string, a
/// legacy `{"type": …}` object or a list, then the first entry of the legacy `licenses` array.
///
/// `npm view`'s array answer is a different shape — one entry per matching version, newest last —
/// so `license_from_npm_view_output` keeps its own reader.
fn license_from_packument_version(version: &Value) -> Option<String> {
    fn text(value: &Value) -> Option<String> {
        let text = match value {
            Value::String(text) => text.trim().to_string(),
            Value::Object(map) => map.get("type")?.as_str()?.trim().to_string(),
            // A few packages list several licenses in `license` itself
            // (`pause-stream@0.0.11` is `["MIT", "Apache2"]`). `npm view` prints
            // the list back and keeps the last entry, so this keeps the last
            // readable one: answering what the old path answered matters more
            // here than choosing between two licenses.
            Value::Array(entries) => return entries.iter().rev().find_map(text),
            _ => return None,
        };
        (!text.is_empty()).then_some(text)
    }

    version.get("license").and_then(text).or_else(|| {
        version
            .get("licenses")
            .and_then(Value::as_array)?
            .first()
            .and_then(text)
    })
}

/// The npm registry configuration for one project, read once per project root.
///
/// `npm config ls --json` fails inside a workspace member, so it runs in the directory `npm
/// prefix` gives. `None` means npm could not tell us; the caller then asks `npm view` first
/// instead of guessing the public registry.
fn npm_project_config(project_root: &Path) -> Option<HashMap<String, String>> {
    type Config = OnceLock<Option<HashMap<String, String>>>;
    type ConfigCache = Mutex<HashMap<PathBuf, Arc<Config>>>;
    static CONFIGS: LazyLock<ConfigCache> = LazyLock::new(Default::default);
    let key = fs::canonicalize(project_root).unwrap_or_else(|_| project_root.to_path_buf());
    let config = CONFIGS.lock().ok().map(|mut cache| {
        cache
            .entry(key)
            .or_insert_with(|| Arc::new(OnceLock::new()))
            .clone()
    });
    match config {
        Some(config) => config
            .get_or_init(|| resolve_npm_project_config(project_root))
            .clone(),
        None => resolve_npm_project_config(project_root),
    }
}

fn resolve_npm_project_config(project_root: &Path) -> Option<HashMap<String, String>> {
    let npm = npm_binary();
    let prefix = crate::command::lookup(
        "npm prefix",
        Command::new(npm).arg("prefix").current_dir(project_root),
    )
    .ok()
    .filter(|output| output.status.success())
    .and_then(|output| String::from_utf8(output.stdout).ok())
    .map(|text| PathBuf::from(text.trim()))
    .filter(|dir| dir.is_dir());
    let config_dir = prefix.as_deref().unwrap_or(project_root);
    let output = crate::command::lookup(
        "npm config",
        Command::new(npm)
            .args(["config", "ls", "--json"])
            .current_dir(config_dir),
    )
    .ok()?;
    if !output.status.success() {
        return None;
    }
    let json: Value = serde_json::from_slice(&output.stdout).ok()?;
    registry_config_from_npm_json(&json)
}

/// The registry keys from `npm config ls --json`. A successful answer always states `registry`;
/// an error object (e.g. `ENOWORKSPACES`) carries none and makes this `None` as well.
fn registry_config_from_npm_json(json: &Value) -> Option<HashMap<String, String>> {
    let config: HashMap<String, String> = json
        .as_object()?
        .iter()
        .filter(|(key, _)| key.as_str() == "registry" || key.ends_with(":registry"))
        .filter_map(|(key, value)| {
            let value = value.as_str()?.trim();
            (!value.is_empty()).then(|| (key.clone(), value.to_string()))
        })
        .collect();
    config.contains_key("registry").then_some(config)
}

fn npm_binary() -> &'static str {
    #[cfg(windows)]
    {
        "npm.cmd"
    }
    #[cfg(not(windows))]
    {
        "npm"
    }
}

fn registry_from_config(config: &HashMap<String, String>, package_name: &str) -> String {
    // A scope's own registry wins for that scope's packages: npm resolves `@scope:registry`
    // before `registry`.
    let scope_key = package_name
        .strip_prefix('@')
        .and_then(|rest| rest.split('/').next())
        .map(|scope| format!("@{scope}:registry"));
    let url = scope_key
        .and_then(|key| config.get(&key).cloned())
        .or_else(|| config.get("registry").cloned())
        .filter(|url| !url.trim().is_empty())
        .unwrap_or_else(|| DEFAULT_NPM_REGISTRY.to_string());
    url.trim().trim_end_matches('/').to_string()
}

/// The license of one exact version, from its directory in pnpm's virtual store.
///
/// This is the only lookup that can tell two installed versions apart: `node_modules/<name>` holds
/// whichever version was hoisted, so it answers for that one no matter which was asked about. The
/// store spells a scope's `/` as `+`, and a directory for a package with peers carries a `_` suffix.
fn get_license_from_pnpm_metadata(
    project_root: &Path,
    package_name: &str,
    version: &str,
) -> Option<String> {
    let store = project_root.join("node_modules").join(".pnpm");
    let expected = format!("{}@{version}", package_name.replace('/', "+"));

    let entries = fs::read_dir(&store).ok()?;
    for entry in entries.flatten() {
        let dir_name = entry.file_name();
        let dir_name = dir_name.to_string_lossy();
        let matches = dir_name == expected.as_str()
            || dir_name
                .strip_prefix(expected.as_str())
                .is_some_and(|rest| rest.starts_with('_'));
        if !matches {
            continue;
        }

        let package_json_path = entry
            .path()
            .join("node_modules")
            .join(package_name)
            .join("package.json");
        let content = fs::read_to_string(&package_json_path).ok()?;
        let json = serde_json::from_str::<Value>(&content).ok()?;
        return json
            .get("license")
            .and_then(|l| l.as_str())
            .filter(|license| !license.is_empty() && *license != "UNLICENSED")
            .map(str::to_string);
    }

    None
}

fn get_license_from_local_license_file(project_root: &Path, package_name: &str) -> Option<String> {
    let package_dirs = if package_name.starts_with('@') {
        let parts: Vec<&str> = package_name.splitn(2, '/').collect();
        if parts.len() == 2 {
            vec![
                project_root
                    .join("node_modules")
                    .join(parts[0])
                    .join(parts[1]),
                project_root
                    .join("node_modules")
                    .join(".pnpm")
                    .join("node_modules")
                    .join(parts[0])
                    .join(parts[1]),
            ]
        } else {
            return None;
        }
    } else {
        vec![
            project_root.join("node_modules").join(package_name),
            project_root
                .join("node_modules")
                .join(".pnpm")
                .join("node_modules")
                .join(package_name),
        ]
    };

    for dir in package_dirs {
        if let Some(license) = detect_license_in_dir(&dir) {
            log(
                LogLevel::Info,
                &format!("Found license file for {package_name} in {}", dir.display()),
            );
            return Some(license);
        }
    }

    None
}

fn clean_version_string(version: &str) -> String {
    version
        .trim_start_matches('^')
        .trim_start_matches('~')
        .trim_start_matches(">=")
        .trim_start_matches('>')
        .trim_start_matches("<=")
        .trim_start_matches('<')
        .trim_start_matches('=')
        .split_whitespace()
        .next()
        .unwrap_or(version)
        .to_string()
}

#[allow(dead_code)]
fn parse_package_json_dependencies(
    package_json_path: &str,
) -> Result<HashMap<String, String>, String> {
    log(
        LogLevel::Info,
        &format!("Parsing dependencies directly from: {package_json_path}"),
    );

    let content = std::fs::read_to_string(package_json_path)
        .map_err(|e| format!("Failed to read package.json: {e}"))?;

    let package_json: PackageJson =
        serde_json::from_str(&content).map_err(|e| format!("Failed to parse package.json: {e}"))?;

    let all_deps = package_json.get_all_dependencies();

    log(
        LogLevel::Info,
        &format!(
            "Found {} total dependencies in package.json",
            all_deps.len()
        ),
    );

    log_debug("Dependencies from package.json", &all_deps);

    Ok(all_deps)
}

/// The dependencies of a pnpm project, one entry per installed name and version.
///
/// The lockfile is the answer whenever it can be read: it names every package pnpm installed, once
/// per version, and nothing else. Everything else only runs when it cannot be read, because each of
/// those sees something the lockfile does not mean. The disk scans count whatever sits in
/// `node_modules`, including packages an earlier install left behind, and name-keyed merging of
/// several sources is what reported more packages than `pnpm list` did (#98).
fn analyze_pnpm_project(project_root: &Path) -> Vec<(String, String)> {
    match read_pnpm_lockfile(project_root) {
        Ok(packages) => {
            log(
                LogLevel::Info,
                &format!("pnpm-lock.yaml lists {} package(s)", packages.len()),
            );
            packages
        }
        Err(e) => {
            log(
                LogLevel::Warn,
                &format!("Could not read pnpm-lock.yaml ({e}); falling back to pnpm list and node_modules"),
            );
            analyze_pnpm_project_without_lockfile(project_root)
                .into_iter()
                .collect()
        }
    }
}

/// Every source other than the lockfile, merged by name. Only for a lockfile that cannot be read.
fn analyze_pnpm_project_without_lockfile(project_root: &Path) -> HashMap<String, String> {
    let mut all_deps = HashMap::new();

    log(LogLevel::Info, "Method 1: pnpm list commands");
    let before_pnpm_commands = all_deps.len();

    if let Ok(deps) = try_pnpm_list_all_dependencies(project_root) {
        if !deps.is_empty() {
            log(
                LogLevel::Info,
                &format!("pnpm list all found {} dependencies", deps.len()),
            );
            all_deps.extend(deps);
        }
    }

    if all_deps.len() == before_pnpm_commands {
        for pnpm_method in [
            try_pnpm_list_comprehensive,
            try_pnpm_list_flat,
            try_pnpm_list_recursive_json,
        ] {
            if let Ok(deps) = pnpm_method(project_root) {
                if !deps.is_empty() {
                    log(
                        LogLevel::Info,
                        &format!("pnpm command found {} dependencies", deps.len()),
                    );
                    all_deps.extend(deps);
                    break;
                }
            }
        }
    }

    log(
        LogLevel::Info,
        &format!(
            "Total after pnpm commands: {} (added {})",
            all_deps.len(),
            all_deps.len().saturating_sub(before_pnpm_commands)
        ),
    );

    log(LogLevel::Info, "Method 2: .pnpm virtual store analysis");
    let before_virtual_store = all_deps.len();
    if let Ok(virtual_store_deps) = analyze_pnpm_virtual_store_comprehensive(project_root) {
        log(
            LogLevel::Info,
            &format!(
                "Virtual store analysis found {} dependencies",
                virtual_store_deps.len()
            ),
        );
        all_deps.extend(virtual_store_deps);
    }
    log(
        LogLevel::Info,
        &format!(
            "Total after virtual store: {} (added {})",
            all_deps.len(),
            all_deps.len().saturating_sub(before_virtual_store)
        ),
    );

    log(LogLevel::Info, "Method 3: node_modules symlink resolution");
    let before_symlinks = all_deps.len();
    if let Ok(symlink_deps) = resolve_pnpm_symlinks(project_root) {
        log(
            LogLevel::Info,
            &format!(
                "Symlink resolution found {} dependencies",
                symlink_deps.len()
            ),
        );
        all_deps.extend(symlink_deps);
    }
    log(
        LogLevel::Info,
        &format!(
            "Total after symlinks: {} (added {})",
            all_deps.len(),
            all_deps.len().saturating_sub(before_symlinks)
        ),
    );

    log(LogLevel::Info, "Method 4: Deep .pnpm directory scanning");
    let before_deep_scan = all_deps.len();
    if let Ok(deep_scan_deps) = deep_scan_pnpm_store(project_root) {
        log(
            LogLevel::Info,
            &format!(
                "Deep .pnpm scan found {} dependencies",
                deep_scan_deps.len()
            ),
        );
        all_deps.extend(deep_scan_deps);
    }
    log(
        LogLevel::Info,
        &format!(
            "Total after deep scan: {} (added {})",
            all_deps.len(),
            all_deps.len().saturating_sub(before_deep_scan)
        ),
    );

    if all_deps.len() < 200 {
        log(LogLevel::Info, "Method 5: node_modules scan");
        let before_fallback = all_deps.len();
        if let Ok(fallback_deps) = comprehensive_node_modules_scan(project_root) {
            log(
                LogLevel::Info,
                &format!(
                    "Comprehensive scan found {} dependencies",
                    fallback_deps.len()
                ),
            );
            all_deps.extend(fallback_deps);
        }
        log(
            LogLevel::Info,
            &format!(
                "Total after comprehensive scan: {} (added {})",
                all_deps.len(),
                all_deps.len().saturating_sub(before_fallback)
            ),
        );
    }

    all_deps
}

fn try_pnpm_list_comprehensive(project_root: &Path) -> Result<HashMap<String, String>, String> {
    log(
        LogLevel::Info,
        "Attempting: pnpm list --depth=Infinity --json --prod --dev",
    );

    let output = crate::command::list(
        "pnpm list",
        Command::new("pnpm")
            .args([
                "list",
                "--depth=Infinity",
                "--json",
                "--prod",
                "--dev",
                "--no-optional",
            ])
            .current_dir(project_root),
    )
    .map_err(|e| format!("pnpm list comprehensive failed: {e}"))?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(format!("pnpm list failed: {stderr}"));
    }

    let stdout_str = String::from_utf8_lossy(&output.stdout);
    let mut dependencies = HashMap::new();

    if let Ok(json) = serde_json::from_str::<Value>(&stdout_str) {
        if let Some(projects) = json.as_array() {
            for project in projects {
                extract_all_pnpm_dependencies(project, &mut dependencies);
            }
        } else {
            extract_all_pnpm_dependencies(&json, &mut dependencies);
        }
    }

    Ok(dependencies)
}

fn extract_all_pnpm_dependencies(project: &Value, deps: &mut HashMap<String, String>) {
    let dep_types = [
        "dependencies",
        "devDependencies",
        "optionalDependencies",
        "peerDependencies",
    ];

    for dep_type in &dep_types {
        if let Some(dep_obj) = project.get(dep_type).and_then(|d| d.as_object()) {
            extract_deps_recursive_pnpm(dep_obj, deps);
        }
    }
}

fn extract_deps_recursive_pnpm(
    deps_obj: &serde_json::Map<String, Value>,
    all_deps: &mut HashMap<String, String>,
) {
    for (name, dep_info) in deps_obj {
        if let Some(version) = dep_info.get("version").and_then(|v| v.as_str()) {
            all_deps.insert(name.clone(), version.to_string());
        }

        if let Some(nested_deps) = dep_info.get("dependencies").and_then(|d| d.as_object()) {
            extract_deps_recursive_pnpm(nested_deps, all_deps);
        }
    }
}

fn try_pnpm_list_flat(project_root: &Path) -> Result<HashMap<String, String>, String> {
    log(
        LogLevel::Info,
        "Attempting: pnpm list --depth=Infinity (flat output)",
    );

    let output = crate::command::list(
        "pnpm list",
        Command::new("pnpm")
            .args(["list", "--depth=Infinity"])
            .current_dir(project_root),
    )
    .map_err(|e| format!("pnpm list flat failed: {e}"))?;

    let stdout_str = String::from_utf8_lossy(&output.stdout);
    let mut dependencies = HashMap::new();

    for line in stdout_str.lines() {
        if let Some((name, version)) = parse_pnpm_tree_line(line) {
            dependencies.insert(name, version);
        }
    }

    Ok(dependencies)
}

fn parse_pnpm_tree_line(line: &str) -> Option<(String, String)> {
    let trimmed = line.trim();

    let clean_line = trimmed
        .trim_start_matches("├── ")
        .trim_start_matches("└── ")
        .trim_start_matches("│   ");

    let parts: Vec<&str> = clean_line.split_whitespace().collect();
    if parts.len() >= 2 {
        let name = parts[0];
        let version = parts[1];

        if version.chars().next().is_some_and(|c| c.is_ascii_digit()) {
            return Some((name.to_string(), version.to_string()));
        }
    }

    None
}

fn try_pnpm_list_recursive_json(project_root: &Path) -> Result<HashMap<String, String>, String> {
    log(LogLevel::Info, "Attempting: pnpm list --recursive --json");

    let output = crate::command::list(
        "pnpm list",
        Command::new("pnpm")
            .args(["list", "--recursive", "--json"])
            .current_dir(project_root),
    )
    .map_err(|e| format!("pnpm list recursive json failed: {e}"))?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(format!("pnpm list recursive failed: {stderr}"));
    }

    let stdout_str = String::from_utf8_lossy(&output.stdout);
    let mut dependencies = HashMap::new();

    if let Ok(json) = serde_json::from_str::<Value>(&stdout_str) {
        if let Some(projects) = json.as_array() {
            for project in projects {
                extract_all_pnpm_dependencies(project, &mut dependencies);
            }
        }
    }

    Ok(dependencies)
}

fn analyze_pnpm_virtual_store_comprehensive(
    project_root: &Path,
) -> Result<HashMap<String, String>, String> {
    let pnpm_dir = project_root.join("node_modules").join(".pnpm");
    if !pnpm_dir.exists() {
        return Ok(HashMap::new());
    }

    log(LogLevel::Info, "Analyzing .pnpm virtual store");
    let mut packages = HashMap::new();

    let entries =
        fs::read_dir(&pnpm_dir).map_err(|e| format!("Failed to read .pnpm directory: {e}"))?;

    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            let dir_name = path.file_name().and_then(|n| n.to_str()).unwrap_or("");

            if let Some((pkg_name, version)) = parse_pnpm_virtual_store_entry(dir_name) {
                packages.insert(pkg_name.clone(), version);

                let nested_modules = path.join("node_modules");
                if nested_modules.exists() {
                    if let Ok(nested_deps) = scan_nested_node_modules(&nested_modules, 0) {
                        packages.extend(nested_deps);
                    }
                }
            }
        }
    }

    log(
        LogLevel::Info,
        &format!("Virtual store analysis found {} packages", packages.len()),
    );
    Ok(packages)
}

fn deep_scan_pnpm_store(project_root: &Path) -> Result<HashMap<String, String>, String> {
    let pnpm_dir = project_root.join("node_modules").join(".pnpm");
    if !pnpm_dir.exists() {
        return Ok(HashMap::new());
    }

    log(LogLevel::Info, "Deep scanning .pnpm directory structure");
    let mut packages = HashMap::new();

    scan_pnpm_directory_recursive(&pnpm_dir, &mut packages, 0)?;

    log(
        LogLevel::Info,
        &format!("Deep .pnpm scan found {} packages", packages.len()),
    );
    Ok(packages)
}

fn scan_pnpm_directory_recursive(
    dir: &Path,
    packages: &mut HashMap<String, String>,
    depth: usize,
) -> Result<(), String> {
    if depth > 10 {
        return Ok(());
    }

    if let Ok(entries) = fs::read_dir(dir) {
        for entry in entries.flatten() {
            let path = entry.path();
            let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("");

            if path.is_dir() {
                if let Some((pkg_name, version)) = parse_any_pnpm_directory_name(name) {
                    packages.insert(pkg_name, version);
                }

                let node_modules_path = path.join("node_modules");
                if node_modules_path.exists() {
                    scan_all_packages_in_node_modules(&node_modules_path, packages)?;
                }

                scan_pnpm_directory_recursive(&path, packages, depth + 1)?;
            }
        }
    }

    Ok(())
}

fn parse_any_pnpm_directory_name(dir_name: &str) -> Option<(String, String)> {
    if let Some((pkg_with_version, _hash)) = dir_name.split_once('_') {
        let pkg_with_version = pkg_with_version.replace('+', "/");
        if let Some((pkg_name, version)) = pkg_with_version.rsplit_once('@') {
            if version.chars().next().is_some_and(|c| c.is_ascii_digit()) {
                return Some((pkg_name.to_string(), version.to_string()));
            }
        }
    }

    if let Some((pkg_name, version)) = dir_name.rsplit_once('@') {
        if version.chars().next().is_some_and(|c| c.is_ascii_digit()) {
            return Some((pkg_name.replace('+', "/"), version.to_string()));
        }
    }

    None
}

fn scan_all_packages_in_node_modules(
    node_modules: &Path,
    packages: &mut HashMap<String, String>,
) -> Result<(), String> {
    if let Ok(entries) = fs::read_dir(node_modules) {
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() {
                let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("");

                if name.starts_with('.') {
                    continue;
                }

                if name.starts_with('@') {
                    if let Ok(scoped_entries) = fs::read_dir(&path) {
                        for scoped_entry in scoped_entries.flatten() {
                            let scoped_path = scoped_entry.path();
                            if scoped_path.is_dir() {
                                let scoped_name = scoped_path
                                    .file_name()
                                    .and_then(|n| n.to_str())
                                    .unwrap_or("");
                                let full_name = format!("{name}/{scoped_name}");

                                if let Some(version) = read_package_version_safe(&scoped_path) {
                                    packages.insert(full_name, version);
                                }
                            }
                        }
                    }
                } else if let Some(version) = read_package_version_safe(&path) {
                    packages.insert(name.to_string(), version);
                }
            }
        }
    }
    Ok(())
}

fn try_pnpm_list_all_dependencies(project_root: &Path) -> Result<HashMap<String, String>, String> {
    log(
        LogLevel::Info,
        "Attempting: pnpm list --all --depth=Infinity --json",
    );

    let output = crate::command::list(
        "pnpm list",
        Command::new("pnpm")
            .args([
                "list",
                "--all",
                "--depth=Infinity",
                "--json",
                "--prod",
                "--dev",
                "--optional",
            ])
            .current_dir(project_root),
    )
    .map_err(|e| format!("pnpm list all failed: {e}"))?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        log(LogLevel::Warn, &format!("pnpm list --all failed: {stderr}"));
        return Err(format!("pnpm list all failed: {stderr}"));
    }

    let stdout_str = String::from_utf8_lossy(&output.stdout);
    let mut dependencies = HashMap::new();

    if let Ok(json) = serde_json::from_str::<Value>(&stdout_str) {
        extract_all_pnpm_dependencies(&json, &mut dependencies);
    }

    Ok(dependencies)
}

fn parse_pnpm_virtual_store_entry(dir_name: &str) -> Option<(String, String)> {
    if let Some((pkg_with_version, _hash)) = dir_name.split_once('_') {
        let pkg_with_version = pkg_with_version.replace('+', "/");

        if let Some((pkg_name, version)) = pkg_with_version.rsplit_once('@') {
            if version.chars().next().is_some_and(|c| c.is_ascii_digit()) {
                return Some((pkg_name.to_string(), version.to_string()));
            }
        }
    }

    None
}

fn resolve_pnpm_symlinks(project_root: &Path) -> Result<HashMap<String, String>, String> {
    let node_modules = project_root.join("node_modules");
    if !node_modules.exists() {
        return Ok(HashMap::new());
    }

    log(LogLevel::Info, "Resolving pnpm symlinks");
    let mut packages = HashMap::new();
    let mut visited = HashSet::new();

    scan_pnpm_symlinks_recursive(&node_modules, &mut packages, &mut visited, 0)?;

    log(
        LogLevel::Info,
        &format!("Symlink resolution found {} packages", packages.len()),
    );
    Ok(packages)
}

fn scan_pnpm_symlinks_recursive(
    dir: &Path,
    packages: &mut HashMap<String, String>,
    visited: &mut HashSet<PathBuf>,
    depth: usize,
) -> Result<(), String> {
    if depth > 30 || visited.contains(&dir.to_path_buf()) {
        return Ok(());
    }

    visited.insert(dir.to_path_buf());

    let entries = fs::read_dir(dir)
        .map_err(|e| format!("Failed to read directory {}: {}", dir.display(), e))?;

    for entry in entries.flatten() {
        let path = entry.path();

        if !path.is_dir() {
            continue;
        }

        let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("");

        if name.starts_with('.') {
            continue;
        }

        if name.starts_with('@') {
            if let Ok(scoped_entries) = fs::read_dir(&path) {
                for scoped_entry in scoped_entries.flatten() {
                    let scoped_path = scoped_entry.path();
                    if scoped_path.is_dir() {
                        let scoped_name = scoped_path
                            .file_name()
                            .and_then(|n| n.to_str())
                            .unwrap_or("");
                        let full_name = format!("{name}/{scoped_name}");

                        if let Some(version) = read_package_version_safe(&scoped_path) {
                            packages.insert(full_name, version);
                        }

                        let nested = scoped_path.join("node_modules");
                        if nested.exists() {
                            scan_pnpm_symlinks_recursive(&nested, packages, visited, depth + 1)?;
                        }
                    }
                }
            }
        } else if let Some(version) = read_package_version_safe(&path) {
            packages.insert(name.to_string(), version);

            let nested = path.join("node_modules");
            if nested.exists() {
                scan_pnpm_symlinks_recursive(&nested, packages, visited, depth + 1)?;
            }
        }
    }

    Ok(())
}

fn scan_nested_node_modules(
    node_modules_path: &Path,
    depth: usize,
) -> Result<HashMap<String, String>, String> {
    if depth > 15 {
        return Ok(HashMap::new());
    }

    let mut packages = HashMap::new();

    if let Ok(entries) = fs::read_dir(node_modules_path) {
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() {
                let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("");

                if name.starts_with('.') {
                    continue;
                }

                if name.starts_with('@') {
                    if let Ok(scoped_entries) = fs::read_dir(&path) {
                        for scoped_entry in scoped_entries.flatten() {
                            let scoped_path = scoped_entry.path();
                            if scoped_path.is_dir() {
                                let scoped_name = scoped_path
                                    .file_name()
                                    .and_then(|n| n.to_str())
                                    .unwrap_or("");
                                let full_name = format!("{name}/{scoped_name}");

                                if let Some(version) = read_package_version_safe(&scoped_path) {
                                    packages.insert(full_name, version);
                                }
                            }
                        }
                    }
                } else if let Some(version) = read_package_version_safe(&path) {
                    packages.insert(name.to_string(), version);
                }
            }
        }
    }

    Ok(packages)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use tempfile::TempDir;

    #[test]
    fn test_get_license_from_local_license_file_mit() {
        let temp_dir = TempDir::new().unwrap();
        let package_dir = temp_dir.path().join("node_modules").join("test-pkg");
        fs::create_dir_all(&package_dir).unwrap();

        let license_path = package_dir.join("LICENSE");
        fs::write(&license_path, "MIT License\n\nCopyright (c) 2024").unwrap();

        let result = get_license_from_local_license_file(temp_dir.path(), "test-pkg");
        assert_eq!(result, Some("MIT".to_string()));
    }

    #[test]
    fn test_get_license_from_local_license_file_scoped() {
        let temp_dir = TempDir::new().unwrap();
        let package_dir = temp_dir
            .path()
            .join("node_modules")
            .join("@scope")
            .join("package");
        fs::create_dir_all(&package_dir).unwrap();

        let license_path = package_dir.join("LICENSE.md");
        fs::write(&license_path, "Apache License\nVersion 2.0, January 2004").unwrap();

        let result = get_license_from_local_license_file(temp_dir.path(), "@scope/package");
        assert_eq!(result, Some("Apache-2.0".to_string()));
    }

    #[test]
    fn test_get_license_from_local_license_file_not_found() {
        let temp_dir = TempDir::new().unwrap();
        let result = get_license_from_local_license_file(temp_dir.path(), "nonexistent");
        assert_eq!(result, None);
    }

    #[test]
    fn test_get_license_from_local_license_file_pnpm() {
        let temp_dir = TempDir::new().unwrap();
        let package_dir = temp_dir
            .path()
            .join("node_modules")
            .join(".pnpm")
            .join("node_modules")
            .join("test-pkg");
        fs::create_dir_all(&package_dir).unwrap();

        let license_path = package_dir.join("LICENSE.txt");
        fs::write(
            &license_path,
            "BSD 2-Clause License\n\nRedistribution and use in source and binary forms",
        )
        .unwrap();

        let result = get_license_from_local_license_file(temp_dir.path(), "test-pkg");
        assert_eq!(result, Some("BSD-2-Clause".to_string()));
    }

    #[test]
    fn test_npm_workspace_attribution_array_form() {
        let temp = tempfile::TempDir::new().unwrap();
        let root = temp.path();

        let root_pkg = serde_json::json!({
            "name": "monorepo-root",
            "workspaces": ["packages/*"],
            "dependencies": { "lodash": "^4.0.0" }
        });
        fs::write(
            root.join("package.json"),
            serde_json::to_string(&root_pkg).unwrap(),
        )
        .unwrap();

        let pkg_a = root.join("packages/api");
        fs::create_dir_all(&pkg_a).unwrap();
        fs::write(
            pkg_a.join("package.json"),
            serde_json::json!({
                "name": "@org/api",
                "dependencies": { "express": "^4.0.0", "lodash": "^4.0.0" }
            })
            .to_string(),
        )
        .unwrap();

        let pkg_b = root.join("packages/cli");
        fs::create_dir_all(&pkg_b).unwrap();
        fs::write(
            pkg_b.join("package.json"),
            serde_json::json!({
                "name": "@org/cli",
                "dependencies": { "yargs": "^17.0.0" }
            })
            .to_string(),
        )
        .unwrap();

        let attribution =
            build_npm_workspace_attribution(root, root.join("package.json").to_str().unwrap());

        let lodash = attribution.get("lodash").expect("lodash attributed");
        assert!(lodash.contains("monorepo-root"));
        assert!(lodash.contains("@org/api"));
        assert_eq!(lodash.len(), 2);

        let express = attribution.get("express").expect("express attributed");
        assert_eq!(express.iter().next().unwrap(), "@org/api");

        let yargs = attribution.get("yargs").expect("yargs attributed");
        assert_eq!(yargs.iter().next().unwrap(), "@org/cli");
    }

    #[test]
    fn test_npm_workspace_attribution_object_form() {
        let temp = tempfile::TempDir::new().unwrap();
        let root = temp.path();

        fs::write(
            root.join("package.json"),
            serde_json::json!({
                "name": "root",
                "workspaces": { "packages": ["apps/*"] }
            })
            .to_string(),
        )
        .unwrap();

        let app = root.join("apps/web");
        fs::create_dir_all(&app).unwrap();
        fs::write(
            app.join("package.json"),
            serde_json::json!({
                "name": "web",
                "devDependencies": { "vitest": "^1.0.0" }
            })
            .to_string(),
        )
        .unwrap();

        let attribution =
            build_npm_workspace_attribution(root, root.join("package.json").to_str().unwrap());
        let vitest = attribution.get("vitest").expect("vitest attributed");
        assert_eq!(vitest.iter().next().unwrap(), "web");
    }

    #[test]
    fn test_npm_workspace_attribution_no_workspaces() {
        let temp = tempfile::TempDir::new().unwrap();
        fs::write(
            temp.path().join("package.json"),
            r#"{"name": "single", "dependencies": {"foo": "1.0"}}"#,
        )
        .unwrap();

        let attribution = build_npm_workspace_attribution(
            temp.path(),
            temp.path().join("package.json").to_str().unwrap(),
        );
        assert!(attribution.is_empty());
    }

    fn lockfile(content: &str) -> TempDir {
        let temp = TempDir::new().unwrap();
        fs::write(temp.path().join("pnpm-lock.yaml"), content).unwrap();
        temp
    }

    fn pairs(entries: &[(&str, &str)]) -> Vec<(String, String)> {
        entries
            .iter()
            .map(|(name, version)| (name.to_string(), version.to_string()))
            .collect()
    }

    #[test]
    fn test_pnpm_lockfile_v9() {
        // pnpm 9 and 10: no leading slash, scoped keys quoted, peers only in `snapshots`.
        let temp = lockfile(
            "\
lockfileVersion: '9.0'

importers:
  .:
    dependencies:
      '@babel/core':
        specifier: 7.26.9
        version: 7.26.9
      debug:
        specifier: 4.3.4
        version: 4.3.4(supports-color@8.1.1)
      sibling:
        specifier: workspace:*
        version: link:packages/sibling

packages:
  '@babel/core@7.26.9':
    resolution: {integrity: sha512-deadbeef}
  debug@4.3.4:
    resolution: {integrity: sha512-deadbeef}
  ms@2.0.0:
    resolution: {integrity: sha512-deadbeef}
  ms@2.1.2: {}
  supports-color@8.1.1: {}

snapshots:
  debug@4.3.4(supports-color@8.1.1):
    dependencies:
      ms: 2.1.2
      supports-color: 8.1.1
",
        );

        assert_eq!(
            read_pnpm_lockfile(temp.path()).unwrap(),
            pairs(&[
                ("@babel/core", "7.26.9"),
                ("debug", "4.3.4"),
                ("ms", "2.0.0"),
                ("ms", "2.1.2"),
                ("supports-color", "8.1.1"),
            ])
        );
    }

    #[test]
    fn test_pnpm_lockfile_with_a_leading_environment_document() {
        // Newer pnpm puts the lockfile of the pnpm it pins first, then the project's own.
        let temp = lockfile(
            "\
---
lockfileVersion: '9.0'

importers:
  .:
    packageManagerDependencies:
      pnpm:
        specifier: 12.3.4
        version: 12.3.4

packages:
  '@pnpm/exe@12.3.4':
    resolution: {integrity: sha512-deadbeef}

---
lockfileVersion: '9.0'

importers:
  .:
    dependencies:
      ms:
        specifier: 2.1.2
        version: 2.1.2

packages:
  ms@2.1.2: {}
",
        );

        assert_eq!(
            read_pnpm_lockfile(temp.path()).unwrap(),
            pairs(&[("ms", "2.1.2")])
        );
    }

    #[test]
    fn test_parse_dependency_line_skips_unmet_dependencies() {
        assert_eq!(
            parse_dependency_line("├── debug@4.4.0"),
            Some(("debug".to_string(), "4.4.0".to_string()))
        );
        assert_eq!(
            parse_dependency_line("├── UNMET DEPENDENCY after@0.8.2"),
            None
        );
        assert_eq!(
            parse_dependency_line("└── UNMET OPTIONAL DEPENDENCY fsevents@2.3.3"),
            None
        );
    }

    #[test]
    fn test_workspace_naming_the_root_does_not_recurse() {
        // Mastodon lists "." among its workspaces; this used to overflow the stack.
        let temp = TempDir::new().unwrap();
        let package_json = temp.path().join("package.json");
        fs::write(
            &package_json,
            r#"{"name": "app", "workspaces": [".", "./", "packages/*"], "dependencies": {}}"#,
        )
        .unwrap();

        let found =
            detect_workspace_dependencies(temp.path(), package_json.to_str().unwrap()).unwrap();
        assert!(found.is_empty());
    }

    #[test]
    fn test_pnpm_lockfile_v6() {
        // pnpm 8: a leading slash, peers in parentheses on the key.
        let temp = lockfile(
            "\
lockfileVersion: '6.0'

dependencies:
  '@babel/core':
    specifier: 7.26.9
    version: 7.26.9

packages:
  /@babel/core@7.26.9:
    resolution: {integrity: sha512-deadbeef}
    dev: false
  /debug@4.3.4(supports-color@8.1.1):
    resolution: {integrity: sha512-deadbeef}
  /ms@2.1.2:
    resolution: {integrity: sha512-deadbeef}
",
        );

        assert_eq!(
            read_pnpm_lockfile(temp.path()).unwrap(),
            pairs(&[
                ("@babel/core", "7.26.9"),
                ("debug", "4.3.4"),
                ("ms", "2.1.2")
            ])
        );
    }

    #[test]
    fn test_pnpm_lockfile_v5() {
        // pnpm 7 and older: name and version separated by a slash, peers after an underscore.
        let temp = lockfile(
            "\
lockfileVersion: 5.4

packages:
  /@babel/core/7.26.9:
    resolution: {integrity: sha512-deadbeef}
  /debug/4.3.4_supports-color@8.1.1:
    resolution: {integrity: sha512-deadbeef}
  /ms/2.1.2:
    resolution: {integrity: sha512-deadbeef}
",
        );

        assert_eq!(
            read_pnpm_lockfile(temp.path()).unwrap(),
            pairs(&[
                ("@babel/core", "7.26.9"),
                ("debug", "4.3.4"),
                ("ms", "2.1.2")
            ])
        );
    }

    #[test]
    fn test_pnpm_lockfile_packages_from_outside_the_registry() {
        // The key is a location; the entry's own name and version say what it is.
        let temp = lockfile(
            "\
lockfileVersion: '6.0'

packages:
  github.com/owner/repo/0123abcd:
    resolution: {tarball: https://codeload.github.com/owner/repo/tar.gz/0123abcd}
    name: from-git
    version: 1.2.3
  /tarball@https://example.com/tarball-2.0.0.tgz:
    resolution: {tarball: https://example.com/tarball-2.0.0.tgz}
",
        );

        assert_eq!(
            read_pnpm_lockfile(temp.path()).unwrap(),
            pairs(&[
                ("from-git", "1.2.3"),
                ("tarball", "https://example.com/tarball-2.0.0.tgz"),
            ])
        );
    }

    #[test]
    fn test_pnpm_lockfile_without_packages_is_empty() {
        let temp = lockfile("lockfileVersion: '9.0'\n\nimporters:\n  .: {}\n");
        assert_eq!(read_pnpm_lockfile(temp.path()).unwrap(), Vec::new());
    }

    fn members(
        attribution: &HashMap<String, std::collections::BTreeSet<String>>,
        dep: &str,
    ) -> Vec<String> {
        attribution
            .get(dep)
            .map(|m| m.iter().cloned().collect())
            .unwrap_or_default()
    }

    #[test]
    fn test_pnpm_workspace_attribution_from_importers() {
        // Left over from #98: pnpm workspaces live in pnpm-workspace.yaml, never in package.json.
        let temp = lockfile(
            "\
lockfileVersion: '9.0'

importers:
  .:
    devDependencies:
      typescript:
        specifier: ^5.6.0
        version: 5.6.3
  packages/api:
    dependencies:
      ms:
        specifier: ^2.1.2
        version: 2.1.2
      web:
        specifier: workspace:*
        version: link:../web
  packages/web:
    dependencies:
      ms:
        specifier: ^2.1.2
        version: 2.1.2
    optionalDependencies:
      fsevents:
        specifier: ^2.3.3
        version: 2.3.3

packages:
  ms@2.1.2: {}
  fsevents@2.3.3: {}
  typescript@5.6.3: {}
",
        );
        let root = temp.path();
        fs::write(root.join("package.json"), r#"{"name": "monorepo"}"#).unwrap();
        fs::create_dir_all(root.join("packages/api")).unwrap();
        fs::write(
            root.join("packages/api/package.json"),
            r#"{"name": "@acme/api"}"#,
        )
        .unwrap();
        // No package.json: the directory name stands in.
        fs::create_dir_all(root.join("packages/web")).unwrap();

        let attribution = build_pnpm_workspace_attribution(root);
        assert_eq!(members(&attribution, "typescript"), vec!["monorepo"]);
        assert_eq!(members(&attribution, "ms"), vec!["@acme/api", "web"]);
        assert_eq!(members(&attribution, "fsevents"), vec!["web"]);
    }

    #[test]
    fn test_pnpm_workspace_attribution_lockfile_v5() {
        // 5.x importers map names straight to versions, beside a `specifiers` map.
        let temp = lockfile(
            "\
lockfileVersion: 5.4

importers:
  .:
    specifiers:
      ms: ^2.1.2
    dependencies:
      ms: 2.1.2
  tools:
    specifiers:
      debug: 4.3.4
    devDependencies:
      debug: 4.3.4

packages:
  /ms/2.1.2: {}
  /debug/4.3.4: {}
",
        );
        let attribution = build_pnpm_workspace_attribution(temp.path());
        assert_eq!(members(&attribution, "ms"), vec!["root"]);
        assert_eq!(members(&attribution, "debug"), vec!["tools"]);
        assert!(!attribution.contains_key("specifiers"));
    }

    #[test]
    fn test_pnpm_single_importer_is_not_a_workspace() {
        let temp = lockfile(
            "\
lockfileVersion: '9.0'

importers:
  .:
    dependencies:
      ms:
        specifier: ^2.1.2
        version: 2.1.2

packages:
  ms@2.1.2: {}
",
        );
        assert!(build_pnpm_workspace_attribution(temp.path()).is_empty());
    }

    #[test]
    fn test_unreadable_pnpm_lockfile_is_an_error() {
        let temp = lockfile("packages: [unterminated\n");
        assert!(read_pnpm_lockfile(temp.path()).is_err());
    }

    #[test]
    fn test_pnpm_project_reports_the_lockfile_and_nothing_else() {
        // #98. Everything on disk here is a way the old merged detection reported more than pnpm
        // installed: a store directory left by an earlier install, a hoisted copy of a different
        // version, and a quoted scoped key that used to become its own name.
        let temp = lockfile(
            "\
lockfileVersion: '9.0'

importers:
  .:
    dependencies:
      '@babel/core':
        specifier: ^7.26.9
        version: 7.26.9

packages:
  '@babel/core@7.26.9':
    resolution: {integrity: sha512-deadbeef}
  ms@2.0.0:
    resolution: {integrity: sha512-deadbeef}
  ms@2.1.2:
    resolution: {integrity: sha512-deadbeef}
",
        );
        let root = temp.path();
        for (dir, name, version) in [
            ("@babel+core@7.26.9", "@babel/core", "7.26.9"),
            ("ms@2.0.0", "ms", "2.0.0"),
            ("ms@2.1.2", "ms", "2.1.2"),
            ("orphan@1.0.0", "orphan", "1.0.0"),
        ] {
            let package = root
                .join("node_modules/.pnpm")
                .join(dir)
                .join("node_modules")
                .join(name);
            fs::create_dir_all(&package).unwrap();
            fs::write(
                package.join("package.json"),
                format!(r#"{{"name":"{name}","version":"{version}","license":"MIT"}}"#),
            )
            .unwrap();
        }

        assert_eq!(
            analyze_pnpm_project(root),
            pairs(&[("@babel/core", "7.26.9"), ("ms", "2.0.0"), ("ms", "2.1.2")])
        );
    }

    #[test]
    fn test_pnpm_store_answers_for_the_exact_version() {
        let temp = TempDir::new().unwrap();
        let root = temp.path();
        for (dir, name, license) in [
            ("@scope+pkg@1.0.0", "@scope/pkg", "MIT"),
            ("@scope+pkg@1.0.0-beta.1", "@scope/pkg", "GPL-3.0"),
            ("debug@4.3.4_supports-color@8.1.1", "debug", "MIT"),
            ("debug@2.6.9", "debug", "ISC"),
        ] {
            let package = root
                .join("node_modules/.pnpm")
                .join(dir)
                .join("node_modules")
                .join(name);
            fs::create_dir_all(&package).unwrap();
            fs::write(
                package.join("package.json"),
                format!(r#"{{"name":"{name}","license":"{license}"}}"#),
            )
            .unwrap();
        }

        let license = |name, version| get_license_from_pnpm_metadata(root, name, version);
        assert_eq!(license("@scope/pkg", "1.0.0").as_deref(), Some("MIT"));
        assert_eq!(
            license("@scope/pkg", "1.0.0-beta.1").as_deref(),
            Some("GPL-3.0")
        );
        assert_eq!(license("debug", "4.3.4").as_deref(), Some("MIT"));
        assert_eq!(license("debug", "2.6.9").as_deref(), Some("ISC"));
        assert_eq!(license("debug", "1.0.0"), None);
    }

    #[test]
    fn test_npm_view_output_for_a_range_takes_the_newest_match() {
        // `npm view d@1 license --json`: one entry per matching version, oldest first.
        assert_eq!(
            license_from_npm_view_output("[\n  \"MIT\",\n  \"ISC\",\n  \"ISC\"\n]\n").as_deref(),
            Some("ISC")
        );
        assert_eq!(
            license_from_npm_view_output("\"WTFPL\"\n").as_deref(),
            Some("WTFPL")
        );
        assert_eq!(
            license_from_npm_view_output(r#"[{"type":"MIT"},{"type":"BSD-2-Clause"}]"#).as_deref(),
            Some("BSD-2-Clause")
        );
        assert_eq!(
            license_from_npm_view_output("MIT\n").as_deref(),
            Some("MIT")
        );
    }

    #[test]
    fn test_npm_view_output_never_keeps_json_as_license_text() {
        assert_eq!(license_from_npm_view_output("[]"), None);
        assert_eq!(license_from_npm_view_output("{}"), None);
        assert_eq!(license_from_npm_view_output("[\n  \"ISC\",\n"), None);
        assert_eq!(license_from_npm_view_output(""), None);
        assert_eq!(license_from_npm_view_output("undefined"), None);
    }

    #[test]
    fn npm_config_json_keeps_the_registry_keys() {
        let config = registry_config_from_npm_json(&serde_json::json!({
            "registry": "https://registry.example/",
            "@acme:registry": "https://npm.acme.example/",
            "cache": "/tmp/npm-cache",
            "email": null
        }))
        .unwrap();
        assert_eq!(
            registry_from_config(&config, "left-pad"),
            "https://registry.example"
        );
        assert_eq!(
            registry_from_config(&config, "@acme/widget"),
            "https://npm.acme.example"
        );
        assert_eq!(
            registry_from_config(&config, "@other/widget"),
            "https://registry.example"
        );
    }

    #[test]
    fn npm_config_json_without_a_registry_is_an_error_answer() {
        assert!(registry_config_from_npm_json(&serde_json::json!({
            "error": {"code": "ENOWORKSPACES"}
        }))
        .is_none());
        assert!(registry_config_from_npm_json(&serde_json::json!({})).is_none());
    }

    #[test]
    fn a_scoped_key_beats_the_default_registry() {
        let mut config = HashMap::new();
        config.insert(
            "registry".to_string(),
            "https://registry.example".to_string(),
        );
        config.insert(
            "@acme:registry".to_string(),
            "https://npm.acme.example".to_string(),
        );

        assert_eq!(
            registry_from_config(&config, "@acme/widget"),
            "https://npm.acme.example"
        );
        assert_eq!(
            registry_from_config(&config, "left-pad"),
            "https://registry.example"
        );
        assert_eq!(
            registry_from_config(&HashMap::new(), "@acme/widget"),
            DEFAULT_NPM_REGISTRY
        );
    }

    fn fixture_packument() -> Value {
        serde_json::json!({
            "dist-tags": {"latest": "2.0.0", "next": "3.0.0-rc.1"},
            "versions": {
                "1.0.0": {"license": "ISC"},
                "1.3.0": {"license": "MIT"},
                "1.3.1": {"license": "MIT"},
                "2.0.0": {"license": "Apache-2.0"},
                "3.0.0-rc.1": {"license": "Apache-2.0"}
            }
        })
    }

    #[test]
    fn a_range_takes_the_newest_matching_version() {
        let packument = fixture_packument();
        let pick = |spec| resolve_packument_version(&packument, spec);

        assert_eq!(pick("^1.3.0").as_deref(), Some("1.3.1"));
        assert_eq!(pick("~1.0.0").as_deref(), Some("1.0.0"));
        // npm reads a bare `1.3` as `1.3.x` and a bare `1` as `1.x`.
        assert_eq!(pick("1.3").as_deref(), Some("1.3.1"));
        assert_eq!(pick("1").as_deref(), Some("1.3.1"));
        assert_eq!(pick("1.3.0").as_deref(), Some("1.3.0"));
        assert_eq!(pick("latest").as_deref(), Some("2.0.0"));
        assert_eq!(pick("next").as_deref(), Some("3.0.0-rc.1"));
        assert_eq!(pick("").as_deref(), Some("2.0.0"));
        // A prerelease is only picked by a range that names one, as npm does.
        assert_eq!(pick("*").as_deref(), Some("2.0.0"));
        // A spec no range parser reads keeps the version `npm view` is asked about.
        assert_eq!(pick(">=1.0.0 <2.0.0").as_deref(), Some("1.0.0"));
        assert_eq!(pick("file:../widget"), None);
        assert_eq!(pick("github:acme/widget"), None);
        assert_eq!(pick("^9.0.0"), None);
    }

    #[test]
    fn a_packument_version_states_its_license_three_ways() {
        assert_eq!(
            license_from_packument_version(&serde_json::json!({"license": "MIT"})).as_deref(),
            Some("MIT")
        );
        assert_eq!(
            license_from_packument_version(
                &serde_json::json!({"license": {"type": "BSD-2-Clause"}})
            )
            .as_deref(),
            Some("BSD-2-Clause")
        );
        assert_eq!(
            license_from_packument_version(&serde_json::json!({"licenses": [{"type": "ISC"}]}))
                .as_deref(),
            Some("ISC")
        );
        // npm's marker for a proprietary package, which `npm view` reports as a license too.
        assert_eq!(
            license_from_packument_version(&serde_json::json!({"license": "UNLICENSED"}))
                .as_deref(),
            Some("UNLICENSED")
        );
        assert_eq!(
            license_from_packument_version(&serde_json::json!({"license": ""})),
            None
        );
        // `pause-stream@0.0.11` lists two licenses in `license` itself; `npm view` answers
        // `Apache2` for it, so the HTTP path has to answer the same.
        assert_eq!(
            license_from_packument_version(&serde_json::json!({"license": ["MIT", "Apache2"]}))
                .as_deref(),
            Some("Apache2")
        );
        assert_eq!(
            license_from_packument_version(
                &serde_json::json!({"license": ["MIT", {"type": "ISC"}]})
            )
            .as_deref(),
            Some("ISC")
        );
        assert_eq!(
            license_from_packument_version(&serde_json::json!({"license": []})),
            None
        );
        assert_eq!(
            license_from_packument_version(&serde_json::json!({"license": [1, null]})),
            None
        );
        assert_eq!(license_from_packument_version(&serde_json::json!({})), None);
    }

    #[test]
    fn an_exact_version_is_not_a_caret_range() {
        // `semver` reads a bare `1.3.0` as `^1.3.0`, which matches 1.3.1.
        let req = npm_version_req("1.3.0").unwrap();
        assert!(req.matches(&Version::parse("1.3.0").unwrap()));
        assert!(!req.matches(&Version::parse("1.3.1").unwrap()));
        // A bare `1.3` and `1` stay npm's `1.3.x` and `1.x`.
        assert!(npm_version_req("1.3")
            .unwrap()
            .matches(&Version::parse("1.3.9").unwrap()));
        assert!(!npm_version_req("1.3")
            .unwrap()
            .matches(&Version::parse("1.4.0").unwrap()));
        assert!(!npm_version_req("1")
            .unwrap()
            .matches(&Version::parse("2.0.0").unwrap()));
    }

    #[test]
    fn a_version_without_a_license_field_is_a_question_for_npm_view() {
        // Abbreviated metadata carries no license at all: that is not the package saying it has
        // none, so `npm view` is asked.
        let missing = serde_json::json!({"name": "left-pad", "version": "1.3.0"});
        assert!(matches!(
            answer_from_version(&missing, "left-pad", "1.3.0"),
            RegistryAnswer::Unavailable
        ));
        // A key that is there and empty is.
        let empty = serde_json::json!({"license": ""});
        assert!(matches!(
            answer_from_version(&empty, "left-pad", "1.3.0"),
            RegistryAnswer::NoLicense
        ));
        match answer_from_version(&serde_json::json!({"license": "ISC"}), "left-pad", "1.3.0") {
            RegistryAnswer::License(license) => assert_eq!(license, "ISC"),
            _ => panic!("a stated license was not read"),
        }
    }

    #[test]
    fn a_package_name_is_one_path_segment() {
        let url = registry_url("https://registry.example/npm", &["@acme/widget"]).unwrap();
        assert_eq!(url.as_str(), "https://registry.example/npm/@acme%2Fwidget");

        // `?`, `#` and `%` in a name belong to the segment, not to the URL.
        let url = registry_url("https://registry.example", &["weird%name?#", "1.0.0"]).unwrap();
        assert_eq!(
            url.as_str(),
            "https://registry.example/weird%25name%3F%23/1.0.0"
        );

        // An exact version is its own endpoint below the package.
        let url = registry_url("https://registry.example", &["left-pad", "1.3.0"]).unwrap();
        assert_eq!(url.as_str(), "https://registry.example/left-pad/1.3.0");
    }

    #[test]
    fn a_log_line_carries_no_token() {
        assert_eq!(
            redact("https://user:token@npm.corp/registry/left-pad"),
            "https://npm.corp/registry/left-pad"
        );
        assert_eq!(
            redact("https://registry.npmjs.org/left-pad"),
            "https://registry.npmjs.org/left-pad"
        );
    }

    /// A registry that answers everything with `401`, counting the requests it was asked.
    fn denied_registry() -> (String, std::sync::Arc<std::sync::atomic::AtomicUsize>) {
        use std::io::{Read, Write};
        use std::sync::atomic::AtomicUsize;
        use std::sync::Arc;

        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let seen = Arc::new(AtomicUsize::new(0));
        let counted = Arc::clone(&seen);
        std::thread::spawn(move || {
            for mut stream in listener.incoming().flatten() {
                counted.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                let mut buffer = [0u8; 1024];
                let _ = stream.read(&mut buffer);
                let _ = stream.write_all(
                    b"HTTP/1.1 401 Unauthorized\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                );
            }
        });
        (url, seen)
    }

    /// A registry with only `left-pad` 1.3.0 and a packument whose latest is 1.3.1.
    fn versioned_registry() -> String {
        use std::io::{Read, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        std::thread::spawn(move || {
            for mut stream in listener.incoming().flatten() {
                let mut buffer = [0u8; 2048];
                let read = stream.read(&mut buffer).unwrap_or(0);
                let request = String::from_utf8_lossy(&buffer[..read]);
                let path = request.split_whitespace().nth(1).unwrap_or("/");
                let (status, body) = match path {
                    "/left-pad/1.3.0" => (
                        "200 OK",
                        r#"{"name":"left-pad","version":"1.3.0","license":"ISC"}"#,
                    ),
                    "/left-pad" => (
                        "200 OK",
                        r#"{"name":"left-pad","dist-tags":{"latest":"1.3.1"},"versions":{"1.3.0":{"license":"ISC"},"1.3.1":{"license":"MIT"}}}"#,
                    ),
                    _ => ("404 Not Found", "{}"),
                };
                let _ = write!(
                    stream,
                    "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
            }
        });
        url
    }

    #[test]
    fn an_exact_version_the_registry_lacks_is_unresolved_for_sbom_input() {
        // `--sbom-input` calls `get_license_from_npm_registry_api`, which must not fall back to the
        // latest version's license when the pinned one is gone (`left-pad@1.3.99` was WTFPL).
        let registry = versioned_registry();
        assert_eq!(
            license_from_npm_registry_api_at(&registry, "left-pad", "1.3.99"),
            None
        );
        assert_eq!(
            license_from_npm_registry_api_at(&registry, "left-pad", "1.3.0").as_deref(),
            Some("ISC")
        );
    }

    #[test]
    fn a_registry_that_refused_a_request_is_not_asked_again() {
        use std::sync::atomic::Ordering;

        let (registry, seen) = denied_registry();
        // The first package costs one request that is refused, then npm view answers.
        assert!(matches!(
            license_from_registry(&registry, "left-pad", "1.3.0"),
            RegistryAnswer::Unavailable
        ));
        // The rest of the run pays nothing for that registry.
        assert!(matches!(
            license_from_registry(&registry, "right-pad", "1.3.0"),
            RegistryAnswer::Unavailable
        ));
        assert_eq!(seen.load(Ordering::SeqCst), 1);
    }
}
