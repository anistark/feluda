use rayon::prelude::*;
use regex::Regex;
use serde_json::Value;
use std::collections::{HashMap, HashSet, VecDeque};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Mutex, OnceLock};

use crate::config::FeludaConfig;
use crate::debug::{log, log_debug, log_error, LogLevel};
use crate::licenses::{
    detect_license_in_dir, fetch_licenses_from_github, is_license_restrictive,
    LicenseCompatibility, LicenseInfo,
};
use crate::purl::Ecosystem;

#[derive(Debug, Clone)]
enum CppPackageManager {
    Vcpkg,
    Conan,
    CMake,
    Bazel,
    Unknown,
}

impl CppPackageManager {
    /// The PURL ecosystem for packages declared through this package manager.
    ///
    /// Only Conan has a registered purl type; vcpkg, CMake and Bazel dependencies are named
    /// without a registry behind them, so they carry generic coordinates.
    fn ecosystem(&self) -> Ecosystem {
        match self {
            CppPackageManager::Conan => Ecosystem::Conan,
            _ => Ecosystem::Generic,
        }
    }
}

pub fn analyze_cpp_licenses(
    project_path: &str,
    config: &FeludaConfig,
    no_local: bool,
) -> Vec<LicenseInfo> {
    log(
        LogLevel::Info,
        &format!("Analyzing C++ dependencies from: {project_path}"),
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

    let (direct_dependencies, package_manager) =
        detect_cpp_dependencies_with_type(project_path, config);
    log(
        LogLevel::Info,
        &format!(
            "Found {} direct C++ dependencies",
            direct_dependencies.len()
        ),
    );
    log_debug("Direct C++ dependencies", &direct_dependencies);

    let max_depth = config.dependencies.max_depth;
    log(
        LogLevel::Info,
        &format!("Using max dependency depth: {max_depth}"),
    );

    let ecosystem = package_manager.ecosystem();
    let all_deps = resolve_cpp_dependencies(
        project_path,
        &direct_dependencies,
        package_manager,
        max_depth,
    );
    log(
        LogLevel::Info,
        &format!(
            "Total C++ dependencies (including transitive): {}",
            all_deps.len()
        ),
    );
    log_debug("All C++ dependencies", &all_deps);

    crate::languages::with_lookup_pool(config, || {
        all_deps
            .into_par_iter()
            .map(|(name, version)| {
                log(
                    LogLevel::Info,
                    &format!("Processing dependency: {name} ({version})"),
                );

                let license_result = match ecosystem {
                    Ecosystem::Conan => fetch_license_from_conan_center(&name, &version),
                    _ => fetch_license_for_cpp_dependency(&name, &version, no_local),
                };
                let license = Some(license_result);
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
                    ecosystem,
                    sub_project: None,
                    qualifiers: Default::default(),
                    stated_license: None,
                }
            })
            .collect()
    })
}

fn detect_cpp_dependencies_with_type(
    project_path: &str,
    config: &FeludaConfig,
) -> (Vec<(String, String)>, CppPackageManager) {
    let project_dir = Path::new(project_path).parent().unwrap_or(Path::new("."));

    if let Ok(vcpkg_deps) = parse_vcpkg_dependencies(project_dir, config) {
        log(
            LogLevel::Info,
            &format!("Found {} vcpkg dependencies", vcpkg_deps.len()),
        );
        return (vcpkg_deps, CppPackageManager::Vcpkg);
    }

    if let Ok(conan_deps) = parse_conan_dependencies(project_dir, config) {
        log(
            LogLevel::Info,
            &format!("Found {} conan dependencies", conan_deps.len()),
        );
        return (conan_deps, CppPackageManager::Conan);
    }

    if let Ok(cmake_deps) = parse_cmake_dependencies(project_dir, config) {
        log(
            LogLevel::Info,
            &format!("Found {} cmake dependencies", cmake_deps.len()),
        );
        return (cmake_deps, CppPackageManager::CMake);
    }

    if let Ok(bazel_deps) = parse_bazel_dependencies(project_dir, config) {
        log(
            LogLevel::Info,
            &format!("Found {} bazel dependencies", bazel_deps.len()),
        );
        return (bazel_deps, CppPackageManager::Bazel);
    }

    (Vec::new(), CppPackageManager::Unknown)
}

fn resolve_cpp_dependencies(
    project_path: &str,
    direct_deps: &[(String, String)],
    package_manager: CppPackageManager,
    max_depth: u32,
) -> Vec<(String, String)> {
    let conan_project_options = if matches!(package_manager, CppPackageManager::Conan) {
        let project_dir = Path::new(project_path).parent().unwrap_or(Path::new("."));
        parse_project_conan_options(project_dir)
    } else {
        Vec::new()
    };
    let endpoint = if matches!(package_manager, CppPackageManager::Conan) {
        Some(conan_endpoint())
    } else {
        None
    };
    let resolve_version = |name: &str, version: &str| -> String {
        match endpoint.as_deref() {
            Some(base) => resolve_conan_version_at(base, name, version),
            None => version.to_string(),
        }
    };
    let resolve_children = |name: &str, version: &str| -> Result<Vec<(String, String)>, String> {
        resolve_cpp_transitive_deps(name, version, &package_manager, &conan_project_options)
    };

    resolve_cpp_dependencies_using(direct_deps, max_depth, resolve_version, resolve_children)
}

/// [`resolve_cpp_dependencies`] with the registry and the project's options already settled, so a
/// test can walk a graph of its own with no package manager, registry or network.
fn resolve_cpp_dependencies_using(
    direct_deps: &[(String, String)],
    max_depth: u32,
    resolve_version: impl Fn(&str, &str) -> String,
    resolve_children: impl Fn(&str, &str) -> Result<Vec<(String, String)>, String>,
) -> Vec<(String, String)> {
    log(
        LogLevel::Info,
        &format!("Resolving C++ dependencies (including transitive up to depth {max_depth})"),
    );

    let mut all_dependencies = Vec::new();
    let mut visited = HashSet::new();
    let mut depth_stats = HashMap::new();

    // Add direct dependencies first
    // FIFO, so a package is looked at its shortest distance from a direct dependency: a long path
    // must not mark it visited before its short one is walked, which left what it needs out when it
    // sat at `max_depth`.
    let mut to_process: VecDeque<(String, String, u32)> = VecDeque::new();
    for (name, version) in direct_deps {
        let resolved_version = resolve_version(name, version);
        all_dependencies.push((name.clone(), resolved_version.clone()));
        visited.insert(name.clone());
        to_process.push_back((name.clone(), resolved_version, 0));
        *depth_stats.entry(0u32).or_insert(0) += 1;
    }

    while let Some((name, version, depth)) = to_process.pop_front() {
        if depth >= max_depth {
            log(
                LogLevel::Trace,
                &format!("Skipping {name} - exceeded max depth {max_depth}"),
            );
            continue;
        }

        log(
            LogLevel::Trace,
            &format!("Resolving transitive dependencies for: {name} (depth {depth})"),
        );

        if let Ok(transitive_deps) = resolve_children(&name, &version) {
            log(
                LogLevel::Trace,
                &format!(
                    "Found {} transitive dependencies for {} at depth {}",
                    transitive_deps.len(),
                    name,
                    depth
                ),
            );

            for (dep_name, dep_version) in transitive_deps {
                if !visited.contains(&dep_name) {
                    let resolved_dep_version = resolve_version(&dep_name, &dep_version);
                    visited.insert(dep_name.clone());
                    all_dependencies.push((dep_name.clone(), resolved_dep_version.clone()));
                    to_process.push_back((dep_name, resolved_dep_version, depth + 1));
                    *depth_stats.entry(depth + 1).or_insert(0) += 1;
                } else if dep_version != UNKNOWN_CONAN_VERSION {
                    // One recipe can name the version that another one computes.
                    if let Some(known) = all_dependencies.iter_mut().find(|(name, version)| {
                        *name == dep_name && version == UNKNOWN_CONAN_VERSION
                    }) {
                        known.1 = dep_version.clone();
                        to_process.push_back((dep_name, dep_version, depth + 1));
                    }
                }
            }
        }
    }

    // Log depth statistics
    for depth in 0..=max_depth {
        if let Some(count) = depth_stats.get(&depth) {
            log(
                LogLevel::Info,
                &format!("Depth {depth}: {count} dependencies"),
            );
        }
    }

    log(
        LogLevel::Info,
        &format!(
            "C++ dependency resolution completed. Total dependencies: {} (explored up to depth {})",
            all_dependencies.len(),
            max_depth
        ),
    );

    all_dependencies
}

fn resolve_cpp_transitive_deps(
    package_name: &str,
    version: &str,
    package_manager: &CppPackageManager,
    conan_project_options: &[ConanProjectOption],
) -> Result<Vec<(String, String)>, String> {
    match package_manager {
        CppPackageManager::Vcpkg => resolve_vcpkg_transitive(package_name, version),
        CppPackageManager::Conan => {
            resolve_conan_transitive(package_name, version, conan_project_options)
        }
        CppPackageManager::CMake => resolve_cmake_transitive(package_name, version),
        CppPackageManager::Bazel => resolve_bazel_transitive(package_name, version),
        CppPackageManager::Unknown => Ok(Vec::new()),
    }
}

fn resolve_vcpkg_transitive(
    package_name: &str,
    _version: &str,
) -> Result<Vec<(String, String)>, String> {
    // Try to fetch dependencies from vcpkg registry
    let url = format!(
        "https://raw.githubusercontent.com/microsoft/vcpkg/master/ports/{package_name}/vcpkg.json"
    );

    if let Ok(response) = crate::http_stats::get(&url) {
        if response.status().is_success() {
            if let Ok(json) = response.json::<Value>() {
                let mut dependencies = Vec::new();

                if let Some(deps) = json.get("dependencies").and_then(|d| d.as_array()) {
                    for dep in deps {
                        match dep {
                            Value::String(name) => {
                                dependencies.push((name.clone(), "latest".to_string()));
                            }
                            Value::Object(obj) => {
                                if let Some(name) = obj.get("name").and_then(|n| n.as_str()) {
                                    let version = obj
                                        .get("version")
                                        .and_then(|v| v.as_str())
                                        .unwrap_or("latest");
                                    dependencies.push((name.to_string(), version.to_string()));
                                }
                            }
                            _ => {}
                        }
                    }
                }

                return Ok(dependencies);
            }
        }
    }

    Ok(Vec::new())
}

fn resolve_conan_transitive(
    package_name: &str,
    version: &str,
    project_options: &[ConanProjectOption],
) -> Result<Vec<(String, String)>, String> {
    let endpoint = conan_endpoint();
    Ok(resolve_conan_transitive_at(
        &endpoint,
        package_name,
        version,
        project_options,
    ))
}

fn resolve_conan_transitive_at(
    base_url: &str,
    package_name: &str,
    version: &str,
    project_options: &[ConanProjectOption],
) -> Vec<(String, String)> {
    let resolved_version = resolve_conan_version_at(base_url, package_name, version);
    let overrides = project_options_for_package(project_options, package_name, &resolved_version);
    fetch_conan_recipe_at(base_url, package_name, &resolved_version)
        .map(|recipe| {
            parse_conan_recipe_requires_with_options(&recipe, &resolved_version, &overrides)
                .into_iter()
                .map(|(dep_name, dep_ver)| {
                    let resolved_dep = resolve_conan_version_at(base_url, &dep_name, &dep_ver);
                    (dep_name, resolved_dep)
                })
                .collect()
        })
        .unwrap_or_default()
}

fn resolve_cmake_transitive(
    package_name: &str,
    _version: &str,
) -> Result<Vec<(String, String)>, String> {
    // For CMake, we could try to find installed CMake config files
    // This is complex as it depends on the system and CMake installation

    // Try pkg-config if the package has a .pc file
    if let Ok(output) = crate::command::lookup(
        "pkg-config",
        Command::new("pkg-config").args(["--print-requires", package_name]),
    ) {
        if output.status.success() {
            let stdout_str = String::from_utf8_lossy(&output.stdout);
            let mut dependencies = Vec::new();

            for line in stdout_str.lines() {
                let trimmed = line.trim();
                if !trimmed.is_empty() {
                    let parts: Vec<&str> = trimmed.split_whitespace().collect();
                    if let Some(pkg_name) = parts.first() {
                        let version = if parts.len() > 2
                            && (parts[1] == ">=" || parts[1] == "=" || parts[1] == ">")
                        {
                            parts[2].to_string()
                        } else {
                            "system".to_string()
                        };
                        dependencies.push((pkg_name.to_string(), version));
                    }
                }
            }

            return Ok(dependencies);
        }
    }

    Ok(Vec::new())
}

fn resolve_bazel_transitive(
    package_name: &str,
    _version: &str,
) -> Result<Vec<(String, String)>, String> {
    // For Bazel, we could try to query the build graph
    // This would require being in a Bazel workspace

    // Try to run bazel query for dependencies
    if let Ok(output) = crate::command::list(
        "bazel query",
        Command::new("bazel").args(["query", &format!("deps(@{package_name}//...)")]),
    ) {
        if output.status.success() {
            let stdout_str = String::from_utf8_lossy(&output.stdout);
            let mut dependencies = Vec::new();

            for line in stdout_str.lines() {
                let trimmed = line.trim();
                if trimmed.starts_with('@') && trimmed.contains("//") {
                    if let Some(at_pos) = trimmed.find('@') {
                        if let Some(slash_pos) = trimmed.find("//") {
                            let dep_name = &trimmed[at_pos + 1..slash_pos];
                            if !dep_name.is_empty() && dep_name != package_name {
                                dependencies.push((dep_name.to_string(), "bazel".to_string()));
                            }
                        }
                    }
                }
            }

            return Ok(dependencies);
        }
    }

    Ok(Vec::new())
}

fn parse_vcpkg_dependencies(
    project_dir: &Path,
    _config: &FeludaConfig,
) -> Result<Vec<(String, String)>, String> {
    let vcpkg_json = project_dir.join("vcpkg.json");
    if !vcpkg_json.exists() {
        return Err("No vcpkg.json found".to_string());
    }

    let content =
        fs::read_to_string(&vcpkg_json).map_err(|e| format!("Failed to read vcpkg.json: {e}"))?;

    let json: Value =
        serde_json::from_str(&content).map_err(|e| format!("Failed to parse vcpkg.json: {e}"))?;

    let mut dependencies = Vec::new();

    if let Some(deps) = json.get("dependencies").and_then(|d| d.as_array()) {
        for dep in deps {
            match dep {
                Value::String(name) => {
                    dependencies.push((name.clone(), "latest".to_string()));
                }
                Value::Object(obj) => {
                    if let Some(name) = obj.get("name").and_then(|n| n.as_str()) {
                        let version = obj
                            .get("version")
                            .and_then(|v| v.as_str())
                            .unwrap_or("latest");
                        dependencies.push((name.to_string(), version.to_string()));
                    }
                }
                _ => {}
            }
        }
    }

    Ok(dependencies)
}

fn parse_conan_dependencies(
    project_dir: &Path,
    _config: &FeludaConfig,
) -> Result<Vec<(String, String)>, String> {
    let conanfile_txt = project_dir.join("conanfile.txt");
    let conanfile_py = project_dir.join("conanfile.py");

    if conanfile_txt.exists() {
        parse_conanfile_txt(&conanfile_txt)
    } else if conanfile_py.exists() {
        parse_conanfile_py(&conanfile_py)
    } else {
        Err("No conanfile found".to_string())
    }
}

fn parse_conanfile_txt(conanfile_path: &Path) -> Result<Vec<(String, String)>, String> {
    let content = fs::read_to_string(conanfile_path)
        .map_err(|e| format!("Failed to read conanfile.txt: {e}"))?;

    let mut dependencies = Vec::new();
    let mut in_requires_section = false;

    for line in content.lines() {
        let trimmed = line.trim();

        if trimmed == "[requires]" {
            in_requires_section = true;
            continue;
        }

        if trimmed.starts_with('[') && trimmed.ends_with(']') && trimmed != "[requires]" {
            in_requires_section = false;
            continue;
        }

        if in_requires_section && !trimmed.is_empty() && !trimmed.starts_with('#') {
            if let Some(slash_pos) = trimmed.find('/') {
                let name = &trimmed[..slash_pos];
                let version = &trimmed[slash_pos + 1..];
                let clean_version = version.split(['@', '#']).next().unwrap_or(version).trim();
                dependencies.push((name.to_string(), clean_version.to_string()));
            }
        }
    }

    Ok(dependencies)
}

fn parse_conanfile_py(conanfile_path: &Path) -> Result<Vec<(String, String)>, String> {
    let content = fs::read_to_string(conanfile_path)
        .map_err(|e| format!("Failed to read conanfile.py: {e}"))?;

    // Without a `version` in the class, `self.version` stays a computed value.
    let version_regex = Regex::new(r#"(?m)^(?: {4}|\t)version[ \t]*=[ \t]*["']([^"'\n]+)["']"#)
        .map_err(|e| format!("Failed to compile version regex: {e}"))?;
    let version = version_regex
        .captures(&content)
        .and_then(|cap| cap.get(1))
        .map_or("{self.version}", |version| version.as_str());

    // With no option values every branch is read: a project can get its options from a profile or
    // from the command line too.
    Ok(collect_conan_requires(&content, version, &HashMap::new()))
}

fn parse_cmake_dependencies(
    project_dir: &Path,
    _config: &FeludaConfig,
) -> Result<Vec<(String, String)>, String> {
    let cmake_file = project_dir.join("CMakeLists.txt");
    if !cmake_file.exists() {
        return Err("No CMakeLists.txt found".to_string());
    }

    let content = fs::read_to_string(&cmake_file)
        .map_err(|e| format!("Failed to read CMakeLists.txt: {e}"))?;

    let mut dependencies = Vec::new();

    let fetchcontent_regex = Regex::new(r"FetchContent_Declare\s*\(\s*(\w+)")
        .map_err(|e| format!("Failed to compile FetchContent regex: {e}"))?;

    for cap in fetchcontent_regex.captures_iter(&content) {
        if let Some(dep_name) = cap.get(1) {
            dependencies.push((dep_name.as_str().to_string(), "git".to_string()));
        }
    }

    let find_package_regex = Regex::new(r"find_package\s*\(\s*(\w+)(?:\s+([^)]+))?\)")
        .map_err(|e| format!("Failed to compile find_package regex: {e}"))?;

    for cap in find_package_regex.captures_iter(&content) {
        if let Some(pkg_name) = cap.get(1) {
            let version = cap
                .get(2)
                .map(|v| v.as_str().trim())
                .and_then(|v| {
                    if v.starts_with("REQUIRED") || v.starts_with("COMPONENTS") {
                        None
                    } else {
                        Some(v.split_whitespace().next().unwrap_or("system"))
                    }
                })
                .unwrap_or("system");

            dependencies.push((pkg_name.as_str().to_string(), version.to_string()));
        }
    }

    Ok(dependencies)
}

fn parse_bazel_dependencies(
    project_dir: &Path,
    _config: &FeludaConfig,
) -> Result<Vec<(String, String)>, String> {
    let module_bazel = project_dir.join("MODULE.bazel");
    let workspace = project_dir.join("WORKSPACE");

    if module_bazel.exists() {
        parse_module_bazel(&module_bazel)
    } else if workspace.exists() {
        parse_workspace_bazel(&workspace)
    } else {
        Err("No Bazel build files found".to_string())
    }
}

fn parse_module_bazel(module_path: &Path) -> Result<Vec<(String, String)>, String> {
    let content =
        fs::read_to_string(module_path).map_err(|e| format!("Failed to read MODULE.bazel: {e}"))?;

    let mut dependencies = Vec::new();

    let bazel_dep_regex =
        Regex::new(r#"bazel_dep\s*\(\s*name\s*=\s*"([^"]+)"\s*,\s*version\s*=\s*"([^"]+)""#)
            .map_err(|e| format!("Failed to compile bazel_dep regex: {e}"))?;

    for cap in bazel_dep_regex.captures_iter(&content) {
        if let (Some(name), Some(version)) = (cap.get(1), cap.get(2)) {
            dependencies.push((name.as_str().to_string(), version.as_str().to_string()));
        }
    }

    Ok(dependencies)
}

fn parse_workspace_bazel(workspace_path: &Path) -> Result<Vec<(String, String)>, String> {
    let content =
        fs::read_to_string(workspace_path).map_err(|e| format!("Failed to read WORKSPACE: {e}"))?;

    let mut dependencies = Vec::new();

    let http_archive_regex = Regex::new(r#"http_archive\s*\(\s*name\s*=\s*"([^"]+)""#)
        .map_err(|e| format!("Failed to compile http_archive regex: {e}"))?;

    for cap in http_archive_regex.captures_iter(&content) {
        if let Some(name) = cap.get(1) {
            dependencies.push((name.as_str().to_string(), "archive".to_string()));
        }
    }

    Ok(dependencies)
}

fn fetch_license_for_cpp_dependency(name: &str, version: &str, no_local: bool) -> String {
    match version {
        "latest" | "git" => fetch_license_from_vcpkg_registry(name, no_local),
        v if v.chars().next().unwrap_or('0').is_ascii_digit() => {
            fetch_license_from_conan_center(name, version)
        }
        "system" => {
            if no_local {
                format!("Unknown license (system: {name})")
            } else {
                fetch_license_from_system_package(name)
            }
        }
        _ => format!("Unknown license for {name}: {version}"),
    }
}

fn fetch_license_from_vcpkg_registry(package_name: &str, no_local: bool) -> String {
    let url = format!(
        "https://raw.githubusercontent.com/microsoft/vcpkg/master/ports/{package_name}/vcpkg.json"
    );

    if let Ok(response) = crate::http_stats::get(&url) {
        if response.status().is_success() {
            if let Ok(json) = response.json::<Value>() {
                if let Some(license) = json.get("license").and_then(|l| l.as_str()) {
                    return license.to_string();
                }
            }
        }
    }

    if !no_local {
        // Local fallback: vcpkg installs a copyright file at
        // <VCPKG_ROOT>/installed/<triplet>/share/<port>/copyright.
        if let Some(root) = vcpkg_root() {
            if let Some(license) = detect_license_in_vcpkg_install(&root, package_name) {
                return license;
            }
        }
    }

    format!("Unknown license (vcpkg: {package_name})")
}

/// The vcpkg root, from the `VCPKG_ROOT` env var.
fn vcpkg_root() -> Option<PathBuf> {
    std::env::var("VCPKG_ROOT").ok().map(PathBuf::from)
}

/// Probe a vcpkg tree for an installed port's bundled license file. The triplet
/// (e.g. `x64-linux`) varies, so every `installed/<triplet>/share/<port>/` dir is tried.
fn detect_license_in_vcpkg_install(vcpkg_root: &Path, port: &str) -> Option<String> {
    let installed = vcpkg_root.join("installed");
    let entries = fs::read_dir(&installed).ok()?;
    for entry in entries.flatten() {
        let share_pkg = entry.path().join("share").join(port);
        if let Some(license) = detect_license_in_dir(&share_pkg) {
            return Some(license);
        }
    }
    None
}

fn conan_endpoint_cell() -> &'static Mutex<Option<String>> {
    static ENDPOINT: OnceLock<Mutex<Option<String>>> = OnceLock::new();
    ENDPOINT.get_or_init(|| Mutex::new(None))
}

/// Base URL of the Conan v2 API used for recipe lookups.
///
/// Configured through `[conan] endpoint` or `FELUDA_CONAN_ENDPOINT` via figment, read once per
/// pass, and cleared by [`reset_conan_caches`] between `feluda watch` passes.
fn conan_endpoint() -> String {
    let cell = conan_endpoint_cell();
    if let Ok(cached) = cell.lock() {
        if let Some(endpoint) = cached.as_ref() {
            return endpoint.clone();
        }
    }

    let endpoint = crate::config::load_config()
        .map(|config| config.conan.endpoint)
        .ok()
        .filter(|endpoint| !endpoint.trim().is_empty())
        .map(|endpoint| endpoint.trim_end_matches('/').to_string())
        .unwrap_or_else(|| FeludaConfig::default().conan.endpoint);

    if let Ok(mut cached) = cell.lock() {
        *cached = Some(endpoint.clone());
    }

    endpoint
}

type ConanRecipeCache = HashMap<(String, String, String), Option<String>>;
type ConanVersionsCache = HashMap<(String, String), Option<Vec<String>>>;

/// Process-wide cache of fetched `conanfile.py` recipes keyed by `(endpoint, name, version)`.
///
/// Both transitive dependency resolution and license extraction read the same recipe, so caching
/// avoids requesting the same package twice within a scan.
fn conan_recipe_cache() -> &'static Mutex<ConanRecipeCache> {
    static CACHE: OnceLock<Mutex<ConanRecipeCache>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}

fn conan_versions_cache() -> &'static Mutex<ConanVersionsCache> {
    static CACHE: OnceLock<Mutex<ConanVersionsCache>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}

/// Clear cached Conan endpoint configuration and negative recipe lookups between `feluda watch`
/// passes.
pub(crate) fn reset_conan_caches() {
    if let Ok(mut cache) = conan_recipe_cache().lock() {
        cache.retain(|_, recipe| recipe.is_some());
    }
    if let Ok(mut cache) = conan_versions_cache().lock() {
        cache.retain(|_, versions| versions.is_some());
    }
    if let Ok(mut endpoint) = conan_endpoint_cell().lock() {
        *endpoint = None;
    }
}

fn is_conan_version_range(version: &str) -> bool {
    let trimmed = version.trim();
    trimmed.starts_with('[') && trimmed.ends_with(']') && trimmed.len() >= 2
}

#[derive(Debug, Clone)]
enum ConanVersionPart {
    Num(u64),
    Str(String),
}

impl ConanVersionPart {
    fn parse(seg: &str) -> Self {
        if !seg.is_empty() && seg.bytes().all(|b| b.is_ascii_digit()) {
            if let Ok(n) = seg.parse::<u64>() {
                return Self::Num(n);
            }
        }
        Self::Str(seg.to_string())
    }

    fn cmp_part(&self, other: &Self) -> std::cmp::Ordering {
        match (self, other) {
            (Self::Num(a), Self::Num(b)) => a.cmp(b),
            (Self::Num(a), Self::Str(b)) => a.to_string().cmp(b),
            (Self::Str(a), Self::Num(b)) => a.cmp(&b.to_string()),
            (Self::Str(a), Self::Str(b)) => a.cmp(b),
        }
    }
}

#[derive(Debug, Clone)]
struct ConanVersion {
    parts: Vec<ConanVersionPart>,
    prerelease: Option<Vec<String>>,
}

impl ConanVersion {
    fn parse(raw: &str) -> Option<Self> {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            return None;
        }
        let main_part = trimmed.split('+').next().unwrap_or(trimmed);
        let (core, pre) = match main_part.split_once('-') {
            Some((c, p)) => (
                c,
                Some(
                    p.split('.')
                        .filter(|s| !s.is_empty())
                        .map(str::to_string)
                        .collect::<Vec<_>>(),
                ),
            ),
            None => (main_part, None),
        };
        let mut parts = Vec::new();
        for seg in core.split('.') {
            if seg.is_empty() {
                return None;
            }
            parts.push(ConanVersionPart::parse(seg));
        }
        if parts.is_empty() {
            return None;
        }
        while matches!(parts.last(), Some(ConanVersionPart::Num(0))) {
            parts.pop();
        }
        Some(Self {
            parts,
            prerelease: pre,
        })
    }

    fn part_at(&self, idx: usize) -> ConanVersionPart {
        self.parts
            .get(idx)
            .cloned()
            .unwrap_or(ConanVersionPart::Num(0))
    }

    fn num_at(&self, idx: usize) -> u64 {
        match self.parts.get(idx) {
            Some(ConanVersionPart::Num(n)) => *n,
            _ => 0,
        }
    }

    fn is_prerelease(&self) -> bool {
        self.prerelease.is_some()
    }
}

impl PartialEq for ConanVersion {
    fn eq(&self, other: &Self) -> bool {
        self.cmp(other) == std::cmp::Ordering::Equal
    }
}

impl Eq for ConanVersion {}

impl Ord for ConanVersion {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        use std::cmp::Ordering;
        let max_len = self.parts.len().max(other.parts.len());
        for idx in 0..max_len {
            let ord = self.part_at(idx).cmp_part(&other.part_at(idx));
            if ord != Ordering::Equal {
                return ord;
            }
        }
        match (&self.prerelease, &other.prerelease) {
            (None, None) => Ordering::Equal,
            (Some(_), None) => Ordering::Less,
            (None, Some(_)) => Ordering::Greater,
            (Some(a), Some(b)) => {
                for (x, y) in a.iter().zip(b.iter()) {
                    let ord = match (x.parse::<u64>(), y.parse::<u64>()) {
                        (Ok(xn), Ok(yn)) => xn.cmp(&yn),
                        (Ok(_), Err(_)) => Ordering::Less,
                        (Err(_), Ok(_)) => Ordering::Greater,
                        (Err(_), Err(_)) => x.cmp(y),
                    };
                    if ord != Ordering::Equal {
                        return ord;
                    }
                }
                a.len().cmp(&b.len())
            }
        }
    }
}

impl PartialOrd for ConanVersion {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

fn conan_version_matches_token(version: &ConanVersion, token: &str) -> bool {
    let token = token.trim();
    if token.is_empty() || token == "*" {
        return true;
    }
    if let Some(rest) = token.strip_prefix(">=") {
        return ConanVersion::parse(rest).is_some_and(|bound| version >= &bound);
    }
    if let Some(rest) = token.strip_prefix("<=") {
        return ConanVersion::parse(rest).is_some_and(|bound| version <= &bound);
    }
    if let Some(rest) = token.strip_prefix('>') {
        return ConanVersion::parse(rest).is_some_and(|bound| version > &bound);
    }
    if let Some(rest) = token.strip_prefix('<') {
        return ConanVersion::parse(rest).is_some_and(|bound| version < &bound);
    }
    if let Some(rest) = token.strip_prefix('=') {
        return ConanVersion::parse(rest).is_some_and(|bound| version == &bound);
    }
    if let Some(rest) = token.strip_prefix('^') {
        let Some(bound) = ConanVersion::parse(rest) else {
            return false;
        };
        if version < &bound {
            return false;
        }
        let upper = if bound.num_at(0) > 0 {
            ConanVersion {
                parts: vec![ConanVersionPart::Num(bound.num_at(0) + 1)],
                prerelease: None,
            }
        } else if bound.num_at(1) > 0 {
            ConanVersion {
                parts: vec![
                    ConanVersionPart::Num(0),
                    ConanVersionPart::Num(bound.num_at(1) + 1),
                ],
                prerelease: None,
            }
        } else {
            ConanVersion {
                parts: vec![
                    ConanVersionPart::Num(0),
                    ConanVersionPart::Num(0),
                    ConanVersionPart::Num(bound.num_at(2) + 1),
                ],
                prerelease: None,
            }
        };
        return version < &upper;
    }
    if let Some(rest) = token.strip_prefix('~') {
        let Some(bound) = ConanVersion::parse(rest) else {
            return false;
        };
        if version < &bound {
            return false;
        }
        let seg_count = rest
            .trim()
            .split('+')
            .next()
            .unwrap_or(rest)
            .split('-')
            .next()
            .unwrap_or(rest)
            .split('.')
            .count();
        let upper = if seg_count == 1 {
            ConanVersion {
                parts: vec![ConanVersionPart::Num(bound.num_at(0) + 1)],
                prerelease: None,
            }
        } else {
            ConanVersion {
                parts: vec![
                    ConanVersionPart::Num(bound.num_at(0)),
                    ConanVersionPart::Num(bound.num_at(1) + 1),
                ],
                prerelease: None,
            }
        };
        return version < &upper;
    }
    // Support wildcard ranges such as `1.2.*`, `1.*`, `1.2.x`, `1.2.X`.
    if let Some(prefix) = token
        .strip_suffix(".*")
        .or_else(|| token.strip_suffix(".x"))
        .or_else(|| token.strip_suffix(".X"))
    {
        let Some(lower) = ConanVersion::parse(prefix) else {
            return false;
        };
        let mut upper_parts: Vec<ConanVersionPart> = prefix
            .split('.')
            .filter(|s| !s.is_empty())
            .map(ConanVersionPart::parse)
            .collect();
        match upper_parts.last_mut() {
            Some(ConanVersionPart::Num(n)) => *n += 1,
            _ => return false,
        }
        let upper = ConanVersion {
            parts: upper_parts,
            prerelease: None,
        };
        return version >= &lower && version < &upper;
    }
    ConanVersion::parse(token).is_some_and(|bound| version == &bound)
}

fn conan_version_matches_range(version: &str, range: &str) -> bool {
    let Some(parsed) = ConanVersion::parse(version) else {
        return false;
    };
    let inner = range
        .trim()
        .strip_prefix('[')
        .and_then(|s| s.strip_suffix(']'))
        .unwrap_or(range.trim());

    let mut include_prerelease = false;
    let mut parts = Vec::new();
    for segment in inner.split(',') {
        let seg = segment.trim();
        if seg.eq_ignore_ascii_case("include_prerelease") {
            include_prerelease = true;
        } else if !seg.is_empty() {
            parts.push(seg);
        }
    }
    if parsed.is_prerelease() && !include_prerelease {
        return false;
    }
    let expr = parts.join(" ");
    if expr.trim().is_empty() {
        return false;
    }
    expr.split("||").any(|or_branch| {
        let tokens: Vec<&str> = or_branch.split_whitespace().collect();
        !tokens.is_empty()
            && tokens
                .iter()
                .all(|tok| conan_version_matches_token(&parsed, tok))
    })
}

fn resolve_conan_range_from_versions(range: &str, versions: &[String]) -> Option<String> {
    versions
        .iter()
        .filter(|ver| conan_version_matches_range(ver, range))
        .filter_map(|ver| ConanVersion::parse(ver).map(|parsed| (parsed, ver.clone())))
        .max_by(|(a, _), (b, _)| a.cmp(b))
        .map(|(_, raw)| raw)
}

fn fetch_conan_versions_at(base_url: &str, package_name: &str) -> Option<Vec<String>> {
    if !is_valid_conan_segment(package_name) {
        return None;
    }
    let base = base_url.trim_end_matches('/');
    let key = (base.to_string(), package_name.to_string());
    if let Ok(cache) = conan_versions_cache().lock() {
        if let Some(cached) = cache.get(&key) {
            return cached.clone();
        }
    }

    let url = format!("{base}/v2/conans/search?q={package_name}/*");
    let versions = crate::http_stats::get(&url)
        .ok()
        .filter(|resp| resp.status().is_success())
        .and_then(|resp| resp.json::<Value>().ok())
        .and_then(|json| {
            let results = json.get("results")?.as_array()?;
            let mut found = Vec::new();
            for item in results {
                let Some(raw) = item.as_str() else {
                    continue;
                };
                let stripped = raw.split(['@', '#']).next().unwrap_or(raw).trim();
                if let Some((name, ver)) = stripped.split_once('/') {
                    if name == package_name && is_valid_conan_segment(ver) {
                        found.push(ver.to_string());
                    }
                }
            }
            Some(found)
        });

    if let Ok(mut cache) = conan_versions_cache().lock() {
        cache.insert(key, versions.clone());
    }
    versions
}

fn resolve_conan_version_at(base_url: &str, package_name: &str, version: &str) -> String {
    if !is_conan_version_range(version) {
        return version.to_string();
    }
    fetch_conan_versions_at(base_url, package_name)
        .and_then(|versions| resolve_conan_range_from_versions(version, &versions))
        .unwrap_or_else(|| version.to_string())
}

/// Version of a dependency whose recipe computes it, such as `f"fmt/{fmt_version}"`. Conan Center
/// is never asked about it.
const UNKNOWN_CONAN_VERSION: &str = "Unknown";

/// Check that a single Conan URL path segment (package name, pinned version, or revision id)
/// contains only safe literal path characters and cannot escape its segment.
fn is_valid_conan_segment(segment: &str) -> bool {
    !segment.is_empty()
        && segment != "."
        && segment != ".."
        && segment
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b'_' | b'+'))
}

fn fetch_conan_recipe_at(base_url: &str, package_name: &str, version: &str) -> Option<String> {
    if version == UNKNOWN_CONAN_VERSION
        || !is_valid_conan_segment(package_name)
        || !is_valid_conan_segment(version)
    {
        return None;
    }

    let base = base_url.trim_end_matches('/');
    let key = (
        base.to_string(),
        package_name.to_string(),
        version.to_string(),
    );

    if let Ok(cache) = conan_recipe_cache().lock() {
        if let Some(cached) = cache.get(&key) {
            return cached.clone();
        }
    }

    let recipe = fetch_conan_recipe_uncached(base, package_name, version);

    if let Ok(mut cache) = conan_recipe_cache().lock() {
        cache.insert(key, recipe.clone());
    }

    recipe
}

fn fetch_conan_recipe_uncached(
    base_url: &str,
    package_name: &str,
    version: &str,
) -> Option<String> {
    let latest_url = format!("{base_url}/v2/conans/{package_name}/{version}/_/_/latest");
    let latest_response = crate::http_stats::get(&latest_url).ok()?;
    if !latest_response.status().is_success() {
        return None;
    }

    let latest_json: Value = latest_response.json().ok()?;
    let revision = latest_json.get("revision").and_then(|r| r.as_str())?;
    if !is_valid_conan_segment(revision) {
        return None;
    }

    let recipe_url = format!(
        "{base_url}/v2/conans/{package_name}/{version}/_/_/revisions/{revision}/files/conanfile.py"
    );
    let recipe_response = crate::http_stats::get(&recipe_url).ok()?;
    if !recipe_response.status().is_success() {
        return None;
    }

    recipe_response.text().ok()
}

/// Strip a leading `<ident> =` assignment prefix from a line, returning the trimmed RHS.
fn strip_python_assignment<'a>(line: &'a str, ident: &str) -> Option<&'a str> {
    let rest = line.trim_start().strip_prefix(ident)?;
    if rest
        .chars()
        .next()
        .is_some_and(|c| c.is_ascii_alphanumeric() || c == '_')
    {
        return None;
    }
    let rest = rest.trim_start();
    let rhs = rest.strip_prefix('=')?;
    if rhs.starts_with('=') {
        return None;
    }
    Some(rhs.trim_start())
}

/// Parse a single- or double-quoted Python string literal starting at `bytes[quote_idx]`.
///
/// Returns `(decoded_string, index_after_closing_quote)` when a valid non-f-string literal is
/// present, or `None` if the literal is an f-string or unterminated on this line.
fn parse_python_quoted_literal(
    line: &str,
    prefix_start: usize,
    quote_idx: usize,
) -> Option<(String, usize)> {
    let prefix = &line[prefix_start..quote_idx];
    if prefix.chars().any(|c| matches!(c, 'f' | 'F')) {
        return None;
    }
    parse_python_quoted_text(line, prefix_start, quote_idx)
}

/// Like [`parse_python_quoted_literal`], but also reads an f-string and keeps its `{...}` fields.
fn parse_python_quoted_text(
    line: &str,
    prefix_start: usize,
    quote_idx: usize,
) -> Option<(String, usize)> {
    let prefix = &line[prefix_start..quote_idx];
    let is_raw = prefix.chars().any(|c| matches!(c, 'r' | 'R'));
    let bytes = line.as_bytes();
    let quote = *bytes.get(quote_idx)?;
    if quote != b'"' && quote != b'\'' {
        return None;
    }

    let mut out = String::new();
    let mut i = quote_idx + 1;
    let rest = &line[i..];
    let mut chars = rest.char_indices().peekable();
    while let Some((offset, ch)) = chars.next() {
        let abs = i + offset;
        if ch == '\\' {
            if let Some((esc_off, next_ch)) = chars.next() {
                if is_raw {
                    out.push('\\');
                    out.push(next_ch);
                } else {
                    match next_ch {
                        '\\' => out.push('\\'),
                        '"' => out.push('"'),
                        '\'' => out.push('\''),
                        'n' => out.push('\n'),
                        'r' => out.push('\r'),
                        't' => out.push('\t'),
                        other => {
                            out.push('\\');
                            out.push(other);
                        }
                    }
                }
                let _ = esc_off;
                continue;
            }
            return None;
        }
        if ch as u32 == quote as u32 {
            i = abs + 1;
            return Some((out, i));
        }
        out.push(ch);
    }
    None
}

/// Find the byte index where an optional Python string prefix (`r`, `u`, `b`, `f`, etc.) starts
/// immediately before `quote_idx`.
fn python_string_prefix_start(line: &str, quote_idx: usize) -> usize {
    let bytes = line.as_bytes();
    let mut start = quote_idx;
    while start > 0 && bytes[start - 1].is_ascii_alphabetic() {
        start -= 1;
    }
    let prefix = &line[start..quote_idx];
    let valid_prefix = !prefix.is_empty()
        && prefix.len() <= 2
        && prefix
            .bytes()
            .all(|b| matches!(b, b'r' | b'R' | b'u' | b'U' | b'b' | b'B' | b'f' | b'F'))
        && (start == 0 || !(bytes[start - 1].is_ascii_alphanumeric() || bytes[start - 1] == b'_'));
    if valid_prefix {
        start
    } else {
        quote_idx
    }
}

/// Advance triple-quoted docstring state across a line. Returns `Some(remainder_after_close)`
/// when a multiline docstring closes on this line, or `None` if the whole line is inside it.
fn advance_triple_quote<'a>(line: &'a str, delim: &mut Option<&'static [u8]>) -> Option<&'a str> {
    let target = (*delim)?;
    let bytes = line.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'\\' {
            i += 2;
            continue;
        }
        if bytes[i..].starts_with(target) {
            *delim = None;
            return Some(&line[i + target.len()..]);
        }
        i += 1;
    }
    None
}

/// Advance past a single-line Python quoted string literal starting at `bytes[quote_idx]`.
fn skip_python_quoted_string(bytes: &[u8], quote_idx: usize) -> usize {
    let quote = bytes[quote_idx];
    let mut i = quote_idx + 1;
    while i < bytes.len() {
        if bytes[i] == b'\\' {
            i += 2;
            continue;
        }
        if bytes[i] == quote {
            return i + 1;
        }
        i += 1;
    }
    bytes.len()
}

/// Update `in_triple` if `line` opens an unclosed `"""` or `'''` outside comments and normal
/// single-line string literals.
fn update_triple_quote_state(line: &str, delim: &mut Option<&'static [u8]>) {
    let bytes = line.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if let Some(active) = *delim {
            if bytes[i] == b'\\' {
                i += 2;
                continue;
            }
            if bytes[i..].starts_with(active) {
                *delim = None;
                i += active.len();
            } else {
                i += 1;
            }
            continue;
        }

        match bytes[i] {
            b'#' => break,
            b'"' if bytes[i..].starts_with(b"\"\"\"") => {
                *delim = Some(b"\"\"\"");
                i += 3;
            }
            b'\'' if bytes[i..].starts_with(b"'''") => {
                *delim = Some(b"'''");
                i += 3;
            }
            b'"' | b'\'' => i = skip_python_quoted_string(bytes, i),
            _ => i += 1,
        }
    }
}

/// Collect static string items from a Python RHS expression (a single string, tuple, list, or
/// unparenthesized comma-separated tuple), spanning continuation lines while brackets are open
/// or a line ends with `\`.
///
/// An item that is computed is left out. With `keep_computed`, it is kept when it starts with a
/// string, and the computed parts are `{...}` fields, as in an f-string.
fn collect_python_rhs_strings(
    lines: &[&str],
    start_idx: usize,
    first_rhs: &str,
    keep_computed: bool,
) -> (Vec<String>, usize) {
    let mut items: Vec<String> = Vec::new();
    let mut current_item: Option<String> = None;
    let mut current_invalid = false;
    let mut depth: usize = 0;
    let mut idx = start_idx;

    let flush_item = |items: &mut Vec<String>, current: &mut Option<String>, invalid: &mut bool| {
        if !*invalid {
            if let Some(s) = current.take() {
                if !s.trim().is_empty() {
                    items.push(s);
                }
            }
        } else {
            *current = None;
        }
        *invalid = false;
    };

    loop {
        let segment = if idx == start_idx {
            first_rhs
        } else {
            match lines.get(idx) {
                Some(line) => *line,
                None => break,
            }
        };

        let bytes = segment.as_bytes();
        let mut i = 0;
        let mut trailing_continuation = false;

        while i < bytes.len() {
            match bytes[i] {
                b'#' => break,
                b' ' | b'\t' | b'\r' => i += 1,
                b'\\' if segment[i + 1..].trim().is_empty() => {
                    trailing_continuation = true;
                    break;
                }
                b'(' | b'[' => {
                    depth += 1;
                    i += 1;
                }
                b')' | b']' => {
                    depth = depth.saturating_sub(1);
                    flush_item(&mut items, &mut current_item, &mut current_invalid);
                    i += 1;
                }
                b',' => {
                    flush_item(&mut items, &mut current_item, &mut current_invalid);
                    i += 1;
                }
                b'"' | b'\'' => {
                    let prefix_start = python_string_prefix_start(segment, i);
                    let parsed = if keep_computed {
                        parse_python_quoted_text(segment, prefix_start, i)
                    } else {
                        parse_python_quoted_literal(segment, prefix_start, i)
                    };
                    if let Some((literal, next_i)) = parsed {
                        current_item
                            .get_or_insert_with(String::new)
                            .push_str(&literal);
                        i = next_i;
                    } else {
                        // Skip over an f-string or unparseable literal and mark this item invalid.
                        current_invalid = true;
                        i = skip_python_quoted_string(bytes, i);
                    }
                }
                _ => {
                    // Check if this is a string prefix immediately followed by a quote (e.g. `r"..."`).
                    let mut j = i;
                    while j < bytes.len() && bytes[j].is_ascii_alphabetic() {
                        j += 1;
                    }
                    if j > i && j < bytes.len() && (bytes[j] == b'"' || bytes[j] == b'\'') {
                        i = j;
                    } else {
                        if keep_computed && !current_invalid {
                            // `"fmt/" + version` or `"fmt/%s" % version`
                            if let Some(item) = current_item
                                .as_mut()
                                .filter(|_| matches!(bytes[i], b'+' | b'%'))
                            {
                                item.push_str("{}");
                            }
                            flush_item(&mut items, &mut current_item, &mut current_invalid);
                        }
                        current_invalid = true;
                        i += 1;
                    }
                }
            }
        }

        if depth == 0 && !trailing_continuation {
            break;
        }
        idx += 1;
    }

    flush_item(&mut items, &mut current_item, &mut current_invalid);
    (items, idx)
}

/// Extract the `license` attribute from a Conan `conanfile.py` recipe read as plain text.
///
/// Supports single strings, tuples, and lists (single- or multi-line, single or double quotes).
/// When a recipe lists multiple licenses, distinct entries are joined with `" AND "` to form a
/// single SPDX-style expression, matching how multi-license Go modules are reported.
fn parse_conan_recipe_licenses(recipe: &str) -> Option<String> {
    let lines: Vec<&str> = recipe.lines().collect();
    let mut in_triple: Option<&'static [u8]> = None;
    let mut i = 0;

    while i < lines.len() {
        let raw_line = lines[i];
        let line = if in_triple.is_some() {
            match advance_triple_quote(raw_line, &mut in_triple) {
                Some(rest) => rest,
                None => {
                    i += 1;
                    continue;
                }
            }
        } else {
            raw_line
        };

        if let Some(rhs) = strip_python_assignment(line, "license") {
            let (raw_items, end_idx) = collect_python_rhs_strings(&lines, i, rhs, false);
            let mut licenses: Vec<String> = Vec::new();
            for item in raw_items {
                let trimmed = item.trim();
                if !trimmed.is_empty() && !licenses.iter().any(|existing| existing == trimmed) {
                    licenses.push(trimmed.to_string());
                }
            }
            if !licenses.is_empty() {
                if licenses.len() == 1 {
                    return licenses.into_iter().next();
                }
                let joined = licenses
                    .into_iter()
                    .map(|lic| {
                        if lic.to_ascii_uppercase().contains(" OR ")
                            && !(lic.starts_with('(') && lic.ends_with(')'))
                        {
                            format!("({lic})")
                        } else {
                            lic
                        }
                    })
                    .collect::<Vec<_>>()
                    .join(" AND ");
                return Some(joined);
            }
            i = end_idx + 1;
            continue;
        }

        update_triple_quote_state(line, &mut in_triple);
        i += 1;
    }

    None
}

/// Parse a Conan package reference such as `"termcap/1.3.1"`, `"openssl/1.1.1k@user/channel"`,
/// or `"zlib/1.2.13#rev"` into `(name, version)`. A `{...}` field left in the version is computed by
/// the recipe, which makes the version [`UNKNOWN_CONAN_VERSION`].
fn parse_conan_reference(raw: &str) -> Option<(String, String)> {
    let (name, rest) = raw.trim().split_once('/')?;
    let name = name.trim();
    if !is_valid_conan_segment(name) {
        return None;
    }
    let mut version = rest.split(['@', '#']).next().unwrap_or(rest).trim();
    if version.contains('{') {
        version = UNKNOWN_CONAN_VERSION;
    }
    if version.is_empty() || version.contains('/') {
        return None;
    }
    Some((name.to_string(), version.to_string()))
}

/// Extract the first positional string argument of a `self.requires(...)` call starting right
/// after the opening `(` at `(line_idx, open_col)`.
///
/// Parts that the recipe computes stay in the text as `{...}` fields, as in an f-string.
fn extract_first_call_string_arg(
    lines: &[&str],
    line_idx: usize,
    open_col: usize,
) -> Option<String> {
    let mut idx = line_idx;
    let mut col = open_col;
    let mut value = String::new();
    let mut saw_string = false;

    while let Some(line) = lines.get(idx) {
        let bytes = line.as_bytes();
        let mut i = col;
        while i < bytes.len() {
            match bytes[i] {
                b'#' => break,
                b' ' | b'\t' | b'\r' => i += 1,
                b',' | b')' => {
                    return if saw_string && !value.trim().is_empty() {
                        Some(value)
                    } else {
                        None
                    };
                }
                b'"' | b'\'' => {
                    let prefix_start = python_string_prefix_start(line, i);
                    let (lit, next_i) = parse_python_quoted_text(line, prefix_start, i)?;
                    value.push_str(&lit);
                    saw_string = true;
                    i = next_i;
                }
                b'.' if saw_string => {
                    let args = line[i..].strip_prefix(".format(")?;
                    if args.split(')').next().map(str::trim) == Some("self.version") {
                        value = value.replace("{}", "{self.version}");
                    }
                    return Some(value);
                }
                // `"fmt/" + version` or `"fmt/%s" % version`
                b'+' | b'%' if saw_string => {
                    value.push_str("{}");
                    return Some(value);
                }
                _ => {
                    let mut j = i;
                    while j < bytes.len() && bytes[j].is_ascii_alphabetic() {
                        j += 1;
                    }
                    if j > i && j < bytes.len() && (bytes[j] == b'"' || bytes[j] == b'\'') {
                        i = j;
                    } else {
                        // `"fmt/10.2.1" if ... else "fmt/9.1.0"` counts as its first string. Other
                        // dynamic arguments (e.g. a variable) have no name to report.
                        return saw_string.then_some(value);
                    }
                }
            }
        }
        idx += 1;
        col = 0;
    }

    None
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum ConanOptionValue {
    Bool(bool),
    Str(String),
    Int(i64),
    None,
}

impl ConanOptionValue {
    fn is_truthy(&self) -> bool {
        match self {
            Self::Bool(b) => *b,
            Self::Str(s) => !s.is_empty(),
            Self::Int(n) => *n != 0,
            Self::None => false,
        }
    }
}

/// Strip `# ...` comments outside single- and double-quoted string literals.
fn strip_python_line_comment(line: &str) -> &str {
    let bytes = line.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'#' => return &line[..i],
            b'"' | b'\'' => i = skip_python_quoted_string(bytes, i),
            _ => i += 1,
        }
    }
    line
}

/// Measure leading indentation on a Python line (tabs count as 4 spaces).
fn python_line_indent(line: &str) -> usize {
    let mut indent = 0;
    for b in line.bytes() {
        match b {
            b' ' => indent += 1,
            b'\t' => indent += 4,
            _ => break,
        }
    }
    indent
}

/// Update open bracket depth and trailing-backslash continuation state across one line outside
/// docstrings.
fn update_python_continuation_state(line: &str, paren_depth: &mut usize, continued: &mut bool) {
    let code = strip_python_line_comment(line);
    let bytes = code.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'"' | b'\'' => i = skip_python_quoted_string(bytes, i),
            b'(' | b'[' | b'{' => {
                *paren_depth += 1;
                i += 1;
            }
            b')' | b']' | b'}' => {
                *paren_depth = paren_depth.saturating_sub(1);
                i += 1;
            }
            _ => i += 1,
        }
    }
    *continued = code.trim_end().ends_with('\\');
}

/// Collect a Python RHS expression starting at `first_rhs`, joining continuation lines while
/// brackets are open or a line ends with `\`.
fn collect_python_rhs_expr(lines: &[&str], start_idx: usize, first_rhs: &str) -> (String, usize) {
    let mut buf = String::new();
    let mut depth: usize = 0;
    let mut idx = start_idx;

    loop {
        let segment = if idx == start_idx {
            first_rhs
        } else {
            match lines.get(idx) {
                Some(line) => *line,
                None => break,
            }
        };
        let code = strip_python_line_comment(segment);
        let mut continued = false;
        update_python_continuation_state(code, &mut depth, &mut continued);

        let trimmed = code.trim();
        let piece = if continued {
            trimmed.strip_suffix('\\').unwrap_or(trimmed).trim_end()
        } else {
            trimmed
        };
        if !piece.is_empty() {
            if !buf.is_empty() {
                buf.push(' ');
            }
            buf.push_str(piece);
        }

        if depth == 0 && !continued {
            break;
        }
        idx += 1;
    }

    (buf, idx)
}

/// Split `expr` on a top-level single-byte delimiter (outside quotes and nested brackets).
fn split_python_top_level(expr: &str, delim: u8) -> Vec<&str> {
    let bytes = expr.as_bytes();
    let mut parts = Vec::new();
    let mut start = 0;
    let mut depth: usize = 0;
    let mut i = 0;

    while i < bytes.len() {
        match bytes[i] {
            b'"' | b'\'' => i = skip_python_quoted_string(bytes, i),
            b'(' | b'[' | b'{' => {
                depth += 1;
                i += 1;
            }
            b')' | b']' | b'}' => {
                depth = depth.saturating_sub(1);
                i += 1;
            }
            b if b == delim && depth == 0 => {
                parts.push(&expr[start..i]);
                start = i + 1;
                i += 1;
            }
            _ => i += 1,
        }
    }
    parts.push(&expr[start..]);
    parts
}

/// Find the byte index of the first top-level `:` (outside quotes and nested brackets).
fn find_top_level_colon(expr: &str) -> Option<usize> {
    let bytes = expr.as_bytes();
    let mut depth: usize = 0;
    let mut i = 0;

    while i < bytes.len() {
        match bytes[i] {
            b'"' | b'\'' => i = skip_python_quoted_string(bytes, i),
            b'(' | b'[' | b'{' => {
                depth += 1;
                i += 1;
            }
            b')' | b']' | b'}' => {
                depth = depth.saturating_sub(1);
                i += 1;
            }
            b':' if depth == 0 => return Some(i),
            _ => i += 1,
        }
    }
    None
}

/// Parse a standalone Python literal (`True`, `False`, `None`, quoted string, or integer).
fn parse_python_option_literal(raw: &str) -> Option<ConanOptionValue> {
    let trimmed = raw.trim();
    match trimmed {
        "True" => return Some(ConanOptionValue::Bool(true)),
        "False" => return Some(ConanOptionValue::Bool(false)),
        "None" => return Some(ConanOptionValue::None),
        _ => {}
    }

    if let Ok(n) = trimmed.parse::<i64>() {
        return Some(ConanOptionValue::Int(n));
    }

    // Parse one or more adjacent quoted string literals (Python implicit string concatenation).
    let bytes = trimmed.as_bytes();
    let mut out = String::new();
    let mut i = 0;
    let mut saw_string = false;
    while i < bytes.len() {
        while i < bytes.len() && bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        if i >= bytes.len() {
            break;
        }
        let mut q = i;
        while q < bytes.len() && bytes[q].is_ascii_alphabetic() {
            q += 1;
        }
        if q < bytes.len() && (bytes[q] == b'"' || bytes[q] == b'\'') {
            let prefix_start = python_string_prefix_start(trimmed, q);
            if prefix_start != i {
                return None;
            }
            let (lit, next_i) = parse_python_quoted_literal(trimmed, prefix_start, q)?;
            out.push_str(&lit);
            saw_string = true;
            i = next_i;
        } else {
            return None;
        }
    }

    if saw_string {
        Some(ConanOptionValue::Str(out))
    } else {
        None
    }
}

/// Parse a Conan 1 `"key=value"` option string into `(key, value)`.
fn parse_conan_kv_option(entry: &str) -> Option<(String, ConanOptionValue)> {
    let (k, v) = entry.split_once('=')?;
    let key = k.trim();
    if key.is_empty() {
        return None;
    }
    let val_str = v.trim();
    let value = match val_str {
        "True" => ConanOptionValue::Bool(true),
        "False" => ConanOptionValue::Bool(false),
        "None" => ConanOptionValue::None,
        _ => val_str
            .parse::<i64>()
            .map(ConanOptionValue::Int)
            .unwrap_or_else(|_| ConanOptionValue::Str(val_str.to_string())),
    };
    Some((key.to_string(), value))
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct ConanProjectOption {
    pattern: String,
    option: String,
    value: ConanOptionValue,
}

fn conan_glob_matches(pattern: &str, text: &str) -> bool {
    let p = pattern.as_bytes();
    let t = text.as_bytes();
    let (mut pi, mut ti) = (0usize, 0usize);
    let mut star_pi: Option<usize> = None;
    let mut star_ti: usize = 0;

    while ti < t.len() {
        if pi < p.len() && p[pi] == t[ti] {
            pi += 1;
            ti += 1;
        } else if pi < p.len() && p[pi] == b'*' {
            star_pi = Some(pi);
            star_ti = ti;
            pi += 1;
        } else if let Some(sp) = star_pi {
            pi = sp + 1;
            star_ti += 1;
            ti = star_ti;
        } else {
            return false;
        }
    }
    while pi < p.len() && p[pi] == b'*' {
        pi += 1;
    }
    pi == p.len()
}

fn conan_option_pattern_matches(pattern: &str, package_name: &str, version: &str) -> bool {
    if pattern == "*" || pattern == "*/*" {
        return true;
    }
    if pattern.contains('/') {
        let target = format!("{package_name}/{version}");
        conan_glob_matches(pattern, &target)
    } else {
        conan_glob_matches(pattern, package_name)
    }
}

fn parse_conanfile_txt_options(content: &str) -> Vec<ConanProjectOption> {
    let mut options = Vec::new();
    let mut in_options_section = false;

    for line in content.lines() {
        let code = strip_python_line_comment(line).trim();
        if code.is_empty() {
            continue;
        }
        if code.starts_with('[') && code.ends_with(']') {
            in_options_section = code == "[options]";
            continue;
        }
        if !in_options_section {
            continue;
        }
        if let Some((pattern, kv)) = code.split_once(':') {
            let pattern = pattern.trim();
            if pattern.is_empty() {
                continue;
            }
            if let Some((option, value)) = parse_conan_kv_option(kv.trim()) {
                options.push(ConanProjectOption {
                    pattern: pattern.to_string(),
                    option,
                    value,
                });
            }
        }
    }

    options
}

fn parse_conanfile_py_options(content: &str) -> Vec<ConanProjectOption> {
    let mut options = Vec::new();
    for (key, value) in parse_conan_default_options(content) {
        if let Some((pattern, option)) = key.split_once(':') {
            let pattern = pattern.trim();
            let option = option.trim();
            if !pattern.is_empty() && !option.is_empty() {
                options.push(ConanProjectOption {
                    pattern: pattern.to_string(),
                    option: option.to_string(),
                    value,
                });
            }
        }
    }
    options
}

fn parse_project_conan_options(project_dir: &Path) -> Vec<ConanProjectOption> {
    let conanfile_txt = project_dir.join("conanfile.txt");
    let conanfile_py = project_dir.join("conanfile.py");

    if conanfile_txt.exists() {
        fs::read_to_string(&conanfile_txt)
            .map(|content| parse_conanfile_txt_options(&content))
            .unwrap_or_default()
    } else if conanfile_py.exists() {
        fs::read_to_string(&conanfile_py)
            .map(|content| parse_conanfile_py_options(&content))
            .unwrap_or_default()
    } else {
        Vec::new()
    }
}

fn project_options_for_package(
    options: &[ConanProjectOption],
    package_name: &str,
    version: &str,
) -> HashMap<String, ConanOptionValue> {
    let mut result = HashMap::new();
    // In Conan, options are applied in declaration order so the last matching rule wins.
    for entry in options {
        if conan_option_pattern_matches(&entry.pattern, package_name, version) {
            result.insert(entry.option.clone(), entry.value.clone());
        }
    }
    result
}

/// Parse `default_options` from a Conan `conanfile.py` recipe read as plain text.
///
/// Returns entries in declaration order so callers that match wildcard patterns preserve Conan's
/// last-match-wins semantics. Handles standard dict literals
/// (`default_options = {"with_x": False, ...}`), legacy `"key=value"` tuples/lists/strings, and
/// follow-up subscript overrides such as `default_options["fPIC"] = True`. Dynamic entries (such
/// as dict comprehensions) are ignored so unknown options remain conservatively included.
fn parse_conan_default_options(recipe: &str) -> Vec<(String, ConanOptionValue)> {
    let lines: Vec<&str> = recipe.lines().collect();
    let mut defaults: Vec<(String, ConanOptionValue)> = Vec::new();
    let mut in_triple: Option<&'static [u8]> = None;
    let mut i = 0;

    while i < lines.len() {
        let raw_line = lines[i];
        let line = if in_triple.is_some() {
            match advance_triple_quote(raw_line, &mut in_triple) {
                Some(rest) => rest,
                None => {
                    i += 1;
                    continue;
                }
            }
        } else {
            raw_line
        };

        if let Some(rhs) = strip_python_assignment(line, "default_options") {
            let (expr, end_idx) = collect_python_rhs_expr(&lines, i, rhs);
            let trimmed = expr.trim();
            if let Some(inner) = trimmed.strip_prefix('{').and_then(|s| s.strip_suffix('}')) {
                for entry in split_python_top_level(inner, b',') {
                    let entry = entry.trim();
                    if entry.is_empty() {
                        continue;
                    }
                    if let Some(colon) = find_top_level_colon(entry) {
                        let key_part = &entry[..colon];
                        let val_part = &entry[colon + 1..];
                        if let (Some(ConanOptionValue::Str(key)), Some(val)) = (
                            parse_python_option_literal(key_part),
                            parse_python_option_literal(val_part),
                        ) {
                            defaults.push((key, val));
                        }
                    }
                }
            } else {
                let (items, _) = collect_python_rhs_strings(&lines, i, rhs, false);
                for item in items {
                    if let Some((key, val)) = parse_conan_kv_option(&item) {
                        defaults.push((key, val));
                    }
                }
            }
            i = end_idx + 1;
            continue;
        }

        // Also support `default_options["key"] = literal` overrides.
        let code = strip_python_line_comment(line).trim();
        if let Some(rest) = code.strip_prefix("default_options[") {
            if let Some((key_part, after_bracket)) = rest.split_once(']') {
                if let Some(rhs) = after_bracket
                    .trim_start()
                    .strip_prefix('=')
                    .filter(|r| !r.starts_with('='))
                {
                    if let (Some(ConanOptionValue::Str(key)), Some(val)) = (
                        parse_python_option_literal(key_part),
                        parse_python_option_literal(rhs),
                    ) {
                        defaults.push((key, val));
                    }
                }
            }
        }

        update_triple_quote_state(line, &mut in_triple);
        i += 1;
    }

    defaults
}

/// Strip matching outer parentheses `( ... )` when the opening `(` closes at the very end.
fn strip_outer_parens(mut expr: &str) -> &str {
    loop {
        let trimmed = expr.trim();
        if !(trimmed.starts_with('(') && trimmed.ends_with(')')) {
            return trimmed;
        }
        let bytes = trimmed.as_bytes();
        let mut depth: usize = 0;
        let mut i = 0;
        let mut closes_at_end = false;
        while i < bytes.len() {
            match bytes[i] {
                b'"' | b'\'' => i = skip_python_quoted_string(bytes, i),
                b'(' | b'[' | b'{' => {
                    depth += 1;
                    i += 1;
                }
                b')' | b']' | b'}' => {
                    depth = depth.saturating_sub(1);
                    if depth == 0 {
                        closes_at_end = i + 1 == bytes.len();
                        break;
                    }
                    i += 1;
                }
                _ => i += 1,
            }
        }
        if closes_at_end {
            expr = &trimmed[1..trimmed.len() - 1];
        } else {
            return trimmed;
        }
    }
}

fn is_ident_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_'
}

fn is_simple_ident(s: &str) -> bool {
    let bytes = s.as_bytes();
    !bytes.is_empty()
        && (bytes[0].is_ascii_alphabetic() || bytes[0] == b'_')
        && bytes.iter().all(|b| is_ident_byte(*b))
}

/// Split `expr` on a top-level Python keyword (`"or"` or `"and"`) outside strings and brackets.
fn split_top_level_keyword<'a>(expr: &'a str, keyword: &str) -> Vec<&'a str> {
    let bytes = expr.as_bytes();
    let kw = keyword.as_bytes();
    let mut parts = Vec::new();
    let mut start = 0;
    let mut depth: usize = 0;
    let mut i = 0;

    while i < bytes.len() {
        match bytes[i] {
            b'"' | b'\'' => i = skip_python_quoted_string(bytes, i),
            b'(' | b'[' | b'{' => {
                depth += 1;
                i += 1;
            }
            b')' | b']' | b'}' => {
                depth = depth.saturating_sub(1);
                i += 1;
            }
            _ if depth == 0 && bytes[i..].starts_with(kw) => {
                let prev_ok = i == 0 || !is_ident_byte(bytes[i - 1]);
                let after = i + kw.len();
                let next_ok = bytes.get(after).is_none_or(|b| !is_ident_byte(*b));
                if prev_ok && next_ok {
                    parts.push(&expr[start..i]);
                    start = after;
                    i = after;
                } else {
                    i += 1;
                }
            }
            _ => i += 1,
        }
    }
    parts.push(&expr[start..]);
    parts
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PyCompOp {
    Eq,
    Ne,
    In,
    NotIn,
    Is,
    IsNot,
    Unsupported,
}

/// Find a single top-level Python comparison operator in `expr`, returning `(lhs, op, rhs)`.
///
/// Chained comparisons (e.g. `a == b == c`) return `Unsupported` so the caller stays conservative.
fn split_top_level_comparison(expr: &str) -> Option<(&str, PyCompOp, &str)> {
    let bytes = expr.as_bytes();
    let mut depth: usize = 0;
    let mut i = 0;
    let mut found: Option<(usize, usize, PyCompOp)> = None;

    while i < bytes.len() {
        match bytes[i] {
            b'"' | b'\'' => {
                i = skip_python_quoted_string(bytes, i);
                continue;
            }
            b'(' | b'[' | b'{' => {
                depth += 1;
                i += 1;
                continue;
            }
            b')' | b']' | b'}' => {
                depth = depth.saturating_sub(1);
                i += 1;
                continue;
            }
            _ if depth > 0 => {
                i += 1;
                continue;
            }
            _ => {}
        }

        let matched = if bytes[i..].starts_with(b"==") {
            Some((i, i + 2, PyCompOp::Eq))
        } else if bytes[i..].starts_with(b"!=") {
            Some((i, i + 2, PyCompOp::Ne))
        } else if bytes[i..].starts_with(b"<=") || bytes[i..].starts_with(b">=") {
            Some((i, i + 2, PyCompOp::Unsupported))
        } else if bytes[i] == b'<' || bytes[i] == b'>' {
            Some((i, i + 1, PyCompOp::Unsupported))
        } else if i == 0 || !is_ident_byte(bytes[i - 1]) {
            if bytes[i..].starts_with(b"is")
                && bytes.get(i + 2).is_some_and(|b| b.is_ascii_whitespace())
            {
                let mut j = i + 2;
                while j < bytes.len() && bytes[j].is_ascii_whitespace() {
                    j += 1;
                }
                if bytes[j..].starts_with(b"not")
                    && bytes.get(j + 3).is_none_or(|b| !is_ident_byte(*b))
                {
                    Some((i, j + 3, PyCompOp::IsNot))
                } else {
                    Some((i, i + 2, PyCompOp::Is))
                }
            } else if bytes[i..].starts_with(b"not")
                && bytes.get(i + 3).is_some_and(|b| b.is_ascii_whitespace())
            {
                let mut j = i + 3;
                while j < bytes.len() && bytes[j].is_ascii_whitespace() {
                    j += 1;
                }
                if bytes[j..].starts_with(b"in")
                    && bytes.get(j + 2).is_none_or(|b| !is_ident_byte(*b))
                {
                    Some((i, j + 2, PyCompOp::NotIn))
                } else {
                    None
                }
            } else if bytes[i..].starts_with(b"in")
                && bytes.get(i + 2).is_none_or(|b| !is_ident_byte(*b))
            {
                Some((i, i + 2, PyCompOp::In))
            } else {
                None
            }
        } else {
            None
        };

        if let Some((op_start, op_end, op)) = matched {
            if found.is_some() {
                return Some(("", PyCompOp::Unsupported, ""));
            }
            found = Some((op_start, op_end, op));
            i = op_end;
        } else {
            i += 1;
        }
    }

    found.map(|(start, end, op)| (&expr[..start], op, &expr[end..]))
}

/// Evaluate a single option expression or literal against `default_options`.
///
/// Recognizes `self.options.<name>`, `self.options.get_safe("<name>")`, `self.options["<name>"]`,
/// `bool(...)`, `str(...)`, and static Python literals. Returns `None` for any unknown option or
/// non-option expression (such as `self.settings.os`).
fn eval_conan_value(
    raw: &str,
    defaults: &HashMap<String, ConanOptionValue>,
) -> Option<ConanOptionValue> {
    let expr = strip_outer_parens(raw);

    if let Some(lit) = parse_python_option_literal(expr) {
        return Some(lit);
    }

    if let Some(inner) = expr.strip_prefix("bool(").and_then(|s| s.strip_suffix(')')) {
        return eval_conan_value(inner, defaults).map(|v| ConanOptionValue::Bool(v.is_truthy()));
    }

    if let Some(inner) = expr.strip_prefix("str(").and_then(|s| s.strip_suffix(')')) {
        return eval_conan_value(inner, defaults).map(|v| match v {
            ConanOptionValue::Str(s) => ConanOptionValue::Str(s),
            ConanOptionValue::Bool(true) => ConanOptionValue::Str("True".to_string()),
            ConanOptionValue::Bool(false) => ConanOptionValue::Str("False".to_string()),
            ConanOptionValue::Int(n) => ConanOptionValue::Str(n.to_string()),
            ConanOptionValue::None => ConanOptionValue::Str("None".to_string()),
        });
    }

    if let Some(rest) = expr.strip_prefix("self.options.") {
        if is_simple_ident(rest) {
            return defaults.get(rest).cloned();
        }
        if let Some(args_str) = rest
            .strip_prefix("get_safe(")
            .and_then(|s| s.strip_suffix(')'))
        {
            let args = split_python_top_level(args_str, b',');
            let first = args.first()?.trim();
            if let Some(ConanOptionValue::Str(key)) = parse_python_option_literal(first) {
                return defaults.get(&key).cloned();
            }
            return None;
        }
        return None;
    }

    if let Some(key_part) = expr
        .strip_prefix("self.options[")
        .and_then(|s| s.strip_suffix(']'))
    {
        if let Some(ConanOptionValue::Str(key)) = parse_python_option_literal(key_part) {
            return defaults.get(&key).cloned();
        }
    }

    None
}

/// Parse a static container literal (`(...)`, `[...]`, `{...}`) into its element values for `in`
/// / `not in` checks.
fn parse_python_literal_collection(raw: &str) -> Option<Vec<ConanOptionValue>> {
    let trimmed = raw.trim();
    let inner = trimmed
        .strip_prefix('(')
        .and_then(|s| s.strip_suffix(')'))
        .or_else(|| trimmed.strip_prefix('[').and_then(|s| s.strip_suffix(']')))
        .or_else(|| trimmed.strip_prefix('{').and_then(|s| s.strip_suffix('}')))?;

    let mut out = Vec::new();
    for part in split_python_top_level(inner, b',') {
        let part = part.trim();
        if part.is_empty() {
            continue;
        }
        out.push(parse_python_option_literal(part)?);
    }
    Some(out)
}

/// Evaluate a Python `if`/`elif` condition against `default_options` using Kleene 3-valued logic.
///
/// Returns `Some(true)` when definitely true under `default_options`, `Some(false)` when
/// definitely false, and `None` when the outcome depends on unknown values (such as
/// `self.settings.os` or options absent from `default_options`).
fn eval_conan_condition(raw: &str, defaults: &HashMap<String, ConanOptionValue>) -> Option<bool> {
    let expr = strip_outer_parens(raw);
    if expr.is_empty() {
        return None;
    }

    let or_parts = split_top_level_keyword(expr, "or");
    if or_parts.len() > 1 {
        let mut all_false = true;
        for part in or_parts {
            match eval_conan_condition(part, defaults) {
                Some(true) => return Some(true),
                Some(false) => {}
                None => all_false = false,
            }
        }
        return if all_false { Some(false) } else { None };
    }

    let and_parts = split_top_level_keyword(expr, "and");
    if and_parts.len() > 1 {
        let mut all_true = true;
        for part in and_parts {
            match eval_conan_condition(part, defaults) {
                Some(false) => return Some(false),
                Some(true) => {}
                None => all_true = false,
            }
        }
        return if all_true { Some(true) } else { None };
    }

    if let Some(rest) = expr.strip_prefix("not") {
        if rest
            .as_bytes()
            .first()
            .is_some_and(|b| b.is_ascii_whitespace() || *b == b'(')
        {
            return eval_conan_condition(rest, defaults).map(|b| !b);
        }
    }

    if let Some((lhs, op, rhs)) = split_top_level_comparison(expr) {
        return match op {
            PyCompOp::Eq => {
                let l = eval_conan_value(lhs, defaults)?;
                let r = eval_conan_value(rhs, defaults)?;
                Some(l == r)
            }
            PyCompOp::Ne => {
                let l = eval_conan_value(lhs, defaults)?;
                let r = eval_conan_value(rhs, defaults)?;
                Some(l != r)
            }
            PyCompOp::Is => {
                let l = eval_conan_value(lhs, defaults)?;
                let r = eval_conan_value(rhs, defaults)?;
                Some(l == r)
            }
            PyCompOp::IsNot => {
                let l = eval_conan_value(lhs, defaults)?;
                let r = eval_conan_value(rhs, defaults)?;
                Some(l != r)
            }
            PyCompOp::In => {
                let l = eval_conan_value(lhs, defaults)?;
                let items = parse_python_literal_collection(rhs)?;
                Some(items.contains(&l))
            }
            PyCompOp::NotIn => {
                let l = eval_conan_value(lhs, defaults)?;
                let items = parse_python_literal_collection(rhs)?;
                Some(!items.contains(&l))
            }
            PyCompOp::Unsupported => None,
        };
    }

    eval_conan_value(expr, defaults).map(|v| v.is_truthy())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum BranchKind {
    If,
    Elif,
    Else,
}

/// Detect whether `trimmed_code` begins a Python `if`, `elif`, or `else` header, returning its
/// kind and the text immediately following the keyword.
fn strip_python_branch_keyword(trimmed_code: &str) -> Option<(BranchKind, &str)> {
    if let Some(rest) = trimmed_code.strip_prefix("if") {
        if rest
            .as_bytes()
            .first()
            .is_some_and(|b| b.is_ascii_whitespace() || *b == b'(')
        {
            return Some((BranchKind::If, rest));
        }
    }
    if let Some(rest) = trimmed_code.strip_prefix("elif") {
        if rest
            .as_bytes()
            .first()
            .is_some_and(|b| b.is_ascii_whitespace() || *b == b'(')
        {
            return Some((BranchKind::Elif, rest));
        }
    }
    if let Some(rest) = trimmed_code.strip_prefix("else") {
        if rest
            .as_bytes()
            .first()
            .is_some_and(|b| b.is_ascii_whitespace() || *b == b':')
        {
            return Some((BranchKind::Else, rest));
        }
    }
    None
}

/// Collect a Python `if`/`elif`/`else` header starting at `lines[start_idx]` up to its terminating
/// top-level `:`, returning `(condition_text, inline_suffix, end_line_idx, inline_col_offset)`.
fn collect_python_branch_header<'a>(
    lines: &[&'a str],
    start_idx: usize,
    after_keyword: &'a str,
) -> Option<(String, &'a str, usize, usize)> {
    let mut cond = String::new();
    let mut depth: usize = 0;
    let mut idx = start_idx;

    loop {
        let segment = if idx == start_idx {
            after_keyword
        } else {
            lines.get(idx).copied()?
        };
        let code = strip_python_line_comment(segment);
        let bytes = code.as_bytes();
        let mut pos = 0;
        while pos < bytes.len() {
            match bytes[pos] {
                b'"' | b'\'' => pos = skip_python_quoted_string(bytes, pos),
                b'(' | b'[' | b'{' => {
                    depth += 1;
                    pos += 1;
                }
                b')' | b']' | b'}' => {
                    depth = depth.saturating_sub(1);
                    pos += 1;
                }
                b':' if depth == 0 => {
                    let before = code[..pos].trim();
                    if !before.is_empty() {
                        if !cond.is_empty() {
                            cond.push(' ');
                        }
                        cond.push_str(before);
                    }
                    let raw_line = lines[idx];
                    let seg_offset = raw_line.len() - segment.len();
                    let inline_offset = seg_offset + pos + 1;
                    let inline_suffix = &code[pos + 1..];
                    return Some((cond, inline_suffix, idx, inline_offset));
                }
                _ => pos += 1,
            }
        }

        let trimmed = code.trim();
        let continued = trimmed.ends_with('\\');
        let piece = if continued {
            trimmed.strip_suffix('\\').unwrap_or(trimmed).trim_end()
        } else {
            trimmed
        };
        if !piece.is_empty() {
            if !cond.is_empty() {
                cond.push(' ');
            }
            cond.push_str(piece);
        }

        if depth == 0 && !continued {
            return None;
        }
        idx += 1;
    }
}

struct ConanIfFrame {
    indent: usize,
    prior_definitely_true: bool,
    skip_current: bool,
}

/// Scan `segment` (outside strings and comments) for `self.requires(...)` calls, invoking
/// `push_ref` for each reference that starts with a string.
fn scan_line_for_self_requires(
    lines: &[&str],
    line_idx: usize,
    segment: &str,
    segment_offset: usize,
    in_triple: &mut Option<&'static [u8]>,
    push_ref: &mut impl FnMut(&str),
) {
    let bytes = segment.as_bytes();
    let mut pos = 0;
    while pos < bytes.len() {
        if let Some(active) = *in_triple {
            if bytes[pos] == b'\\' {
                pos += 2;
                continue;
            }
            if bytes[pos..].starts_with(active) {
                *in_triple = None;
                pos += active.len();
            } else {
                pos += 1;
            }
            continue;
        }

        match bytes[pos] {
            b'#' => break,
            b'"' if bytes[pos..].starts_with(b"\"\"\"") => {
                *in_triple = Some(b"\"\"\"");
                pos += 3;
            }
            b'\'' if bytes[pos..].starts_with(b"'''") => {
                *in_triple = Some(b"'''");
                pos += 3;
            }
            b'"' | b'\'' => pos = skip_python_quoted_string(bytes, pos),
            b's' if bytes[pos..].starts_with(b"self.requires") => {
                let prev_ok =
                    pos == 0 || !(bytes[pos - 1].is_ascii_alphanumeric() || bytes[pos - 1] == b'_');
                let after = pos + "self.requires".len();
                let next_ok = bytes
                    .get(after)
                    .is_none_or(|b| !b.is_ascii_alphanumeric() && *b != b'_');
                if prev_ok && next_ok {
                    let mut k = after;
                    while k < bytes.len() && matches!(bytes[k], b' ' | b'\t') {
                        k += 1;
                    }
                    if bytes.get(k) == Some(&b'(') {
                        if let Some(arg) =
                            extract_first_call_string_arg(lines, line_idx, segment_offset + k + 1)
                        {
                            push_ref(&arg);
                        }
                        pos = k + 1;
                        continue;
                    }
                }
                pos += 1;
            }
            _ => pos += 1,
        }
    }
}

/// Extract runtime dependencies declared in a Conan `conanfile.py` recipe read as plain text.
///
/// Reads both class-level `requires = ...` attributes and `self.requires(...)` calls while
/// skipping branches that are provably false under the recipe's `default_options`, and ignoring
/// comments, docstrings, `tool_requires` / `build_requires` / `test_requires`, component
/// `cpp_info...requires`, and references whose package name is computed. `version` is the version of
/// the package itself, for references such as `f"oatpp/{self.version}"`.
#[cfg(test)]
fn parse_conan_recipe_requires(recipe: &str) -> Vec<(String, String)> {
    parse_conan_recipe_requires_with_options(recipe, "1.2.3", &HashMap::new())
}

fn parse_conan_recipe_requires_with_options(
    recipe: &str,
    version: &str,
    overrides: &HashMap<String, ConanOptionValue>,
) -> Vec<(String, String)> {
    let mut defaults: HashMap<String, ConanOptionValue> =
        parse_conan_default_options(recipe).into_iter().collect();
    for (k, v) in overrides {
        defaults.insert(k.clone(), v.clone());
    }
    collect_conan_requires(recipe, version, &defaults)
}

/// The dependencies in a `conanfile.py`, without the branches that are certainly false with these
/// `options`. An empty map skips no branch.
fn collect_conan_requires(
    recipe: &str,
    version: &str,
    options: &HashMap<String, ConanOptionValue>,
) -> Vec<(String, String)> {
    let lines: Vec<&str> = recipe.lines().collect();
    let mut deps: Vec<(String, String)> = Vec::new();
    let mut seen: HashSet<(String, String)> = HashSet::new();
    let mut in_triple: Option<&'static [u8]> = None;
    let mut if_stack: Vec<ConanIfFrame> = Vec::new();
    let mut paren_depth: usize = 0;
    let mut prev_continued = false;
    let mut i = 0;

    let mut push_ref = |raw: &str| {
        if let Some(pair) = parse_conan_reference(&raw.replace("{self.version}", version)) {
            if seen.insert(pair.clone()) {
                deps.push(pair);
            }
        }
    };

    while i < lines.len() {
        let raw_line = lines[i];
        let was_in_triple = in_triple.is_some();
        let (line, line_offset) = if was_in_triple {
            match advance_triple_quote(raw_line, &mut in_triple) {
                Some(rest) => (rest, raw_line.len() - rest.len()),
                None => {
                    i += 1;
                    continue;
                }
            }
        } else {
            (raw_line, 0)
        };

        let at_statement_start = !was_in_triple && paren_depth == 0 && !prev_continued;
        let code_no_comment = strip_python_line_comment(line);
        let trimmed_code = code_no_comment.trim();

        if at_statement_start && !trimmed_code.is_empty() {
            let indent = python_line_indent(raw_line);
            if let Some((kind, after_kw)) = strip_python_branch_keyword(trimmed_code) {
                if let Some((cond, inline_suffix, end_idx, inline_offset)) =
                    collect_python_branch_header(&lines, i, after_kw)
                {
                    let eval = || {
                        if options.is_empty() {
                            None
                        } else {
                            eval_conan_condition(&cond, options)
                        }
                    };
                    match kind {
                        BranchKind::If => {
                            while if_stack.last().is_some_and(|f| f.indent >= indent) {
                                if_stack.pop();
                            }
                            let outcome = eval();
                            if_stack.push(ConanIfFrame {
                                indent,
                                prior_definitely_true: outcome == Some(true),
                                skip_current: outcome == Some(false),
                            });
                        }
                        BranchKind::Elif => {
                            while if_stack.last().is_some_and(|f| f.indent > indent) {
                                if_stack.pop();
                            }
                            if let Some(frame) = if_stack.last_mut().filter(|f| f.indent == indent)
                            {
                                if frame.prior_definitely_true {
                                    frame.skip_current = true;
                                } else {
                                    let outcome = eval();
                                    frame.skip_current = outcome == Some(false);
                                    if outcome == Some(true) {
                                        frame.prior_definitely_true = true;
                                    }
                                }
                            } else {
                                let outcome = eval();
                                if_stack.push(ConanIfFrame {
                                    indent,
                                    prior_definitely_true: outcome == Some(true),
                                    skip_current: outcome == Some(false),
                                });
                            }
                        }
                        BranchKind::Else => {
                            while if_stack.last().is_some_and(|f| f.indent > indent) {
                                if_stack.pop();
                            }
                            if let Some(frame) = if_stack.last_mut().filter(|f| f.indent == indent)
                            {
                                frame.skip_current = frame.prior_definitely_true;
                            }
                        }
                    }

                    if !inline_suffix.trim().is_empty() {
                        let skipping = if_stack.iter().any(|f| f.skip_current);
                        if !skipping {
                            scan_line_for_self_requires(
                                &lines,
                                end_idx,
                                inline_suffix,
                                inline_offset,
                                &mut in_triple,
                                &mut push_ref,
                            );
                        } else {
                            update_triple_quote_state(inline_suffix, &mut in_triple);
                        }
                        update_python_continuation_state(
                            inline_suffix,
                            &mut paren_depth,
                            &mut prev_continued,
                        );
                        // An inline suite ends on this line; do not skip later statements, while
                        // preserving `prior_definitely_true` for a following `elif`/`else`.
                        if let Some(frame) = if_stack.last_mut().filter(|f| f.indent == indent) {
                            frame.skip_current = false;
                        }
                    } else {
                        paren_depth = 0;
                        prev_continued = false;
                    }

                    i = end_idx + 1;
                    continue;
                }
            }

            while if_stack.last().is_some_and(|f| f.indent >= indent) {
                if_stack.pop();
            }
        }

        let skipping = if_stack.iter().any(|f| f.skip_current);

        if at_statement_start {
            if let Some(rhs) = strip_python_assignment(line, "requires") {
                let (items, end_idx) = collect_python_rhs_strings(&lines, i, rhs, true);
                if !skipping {
                    for item in items {
                        push_ref(&item);
                    }
                }
                paren_depth = 0;
                prev_continued = false;
                i = end_idx + 1;
                continue;
            }
        }

        if skipping {
            update_triple_quote_state(line, &mut in_triple);
        } else {
            scan_line_for_self_requires(
                &lines,
                i,
                line,
                line_offset,
                &mut in_triple,
                &mut push_ref,
            );
        }

        if in_triple.is_none() {
            update_python_continuation_state(line, &mut paren_depth, &mut prev_continued);
        }
        i += 1;
    }

    deps
}

pub(crate) fn fetch_license_from_conan_center(package_name: &str, version: &str) -> String {
    let endpoint = conan_endpoint();
    fetch_license_from_conan_center_at(&endpoint, package_name, version)
}

fn fetch_license_from_conan_center_at(base_url: &str, package_name: &str, version: &str) -> String {
    let resolved_version = resolve_conan_version_at(base_url, package_name, version);
    if let Some(license) = fetch_conan_recipe_at(base_url, package_name, &resolved_version)
        .and_then(|recipe| parse_conan_recipe_licenses(&recipe))
    {
        return license;
    }

    // No local fallback for Conan: its content-addressed cache (~/.conan2/p/<hash>) can't be
    // mapped to a package name without the `conan` CLI, so file probing isn't reliable here.
    format!("Unknown license (conan: {package_name})")
}

fn fetch_license_from_system_package(package_name: &str) -> String {
    if let Ok(output) = crate::command::lookup(
        "pkg-config",
        Command::new("pkg-config").args(["--variable=license", package_name]),
    ) {
        if output.status.success() {
            let license = String::from_utf8_lossy(&output.stdout).trim().to_string();
            if !license.is_empty() {
                return license;
            }
        }
    }

    // Local fallback: Debian-style installs ship a license at /usr/share/doc/<pkg>/copyright.
    if let Some(license) = detect_license_in_dir(&Path::new("/usr/share/doc").join(package_name)) {
        return license;
    }

    format!("Unknown license (system: {package_name})")
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    #[test]
    fn test_detect_license_in_vcpkg_install() {
        let temp_dir = TempDir::new().unwrap();
        // <root>/installed/x64-linux/share/zlib/copyright
        let share_pkg = temp_dir
            .path()
            .join("installed")
            .join("x64-linux")
            .join("share")
            .join("zlib");
        fs::create_dir_all(&share_pkg).unwrap();
        fs::write(
            share_pkg.join("copyright"),
            "zlib License\n\nApache License\nVersion 2.0, January 2004",
        )
        .unwrap();

        assert_eq!(
            detect_license_in_vcpkg_install(temp_dir.path(), "zlib"),
            Some("Apache-2.0".to_string())
        );
        assert_eq!(
            detect_license_in_vcpkg_install(temp_dir.path(), "nonexistent"),
            None
        );
    }

    #[test]
    fn test_parse_vcpkg_dependencies() {
        let temp_dir = TempDir::new().unwrap();
        let vcpkg_json = temp_dir.path().join("vcpkg.json");

        fs::write(
            &vcpkg_json,
            r#"{
  "name": "test-project",
  "version": "1.0.0",
  "dependencies": [
    "boost",
    {
      "name": "opencv",
      "version": "4.5.0"
    }
  ]
}"#,
        )
        .unwrap();

        let config = FeludaConfig::default();
        let result = parse_vcpkg_dependencies(temp_dir.path(), &config).unwrap();

        assert_eq!(result.len(), 2);
        assert!(result.iter().any(|(name, _)| name == "boost"));
        assert!(result
            .iter()
            .any(|(name, version)| name == "opencv" && version == "4.5.0"));
    }

    #[test]
    fn test_parse_conanfile_txt() {
        let temp_dir = TempDir::new().unwrap();
        let conanfile = temp_dir.path().join("conanfile.txt");

        fs::write(
            &conanfile,
            r#"[requires]
boost/1.75.0
openssl/1.1.1k@
zlib/1.2.11

[generators]
cmake
"#,
        )
        .unwrap();

        let result = parse_conanfile_txt(&conanfile).unwrap();

        assert_eq!(result.len(), 3);
        assert!(result
            .iter()
            .any(|(name, version)| name == "boost" && version == "1.75.0"));
        assert!(result
            .iter()
            .any(|(name, version)| name == "openssl" && version == "1.1.1k"));
        assert!(result
            .iter()
            .any(|(name, version)| name == "zlib" && version == "1.2.11"));
    }

    fn conanfile_py_dependencies(body: &str) -> Vec<String> {
        let temp_dir = TempDir::new().unwrap();
        let conanfile = temp_dir.path().join("conanfile.py");
        fs::write(
            &conanfile,
            format!("from conan import ConanFile\n\n\nclass App(ConanFile):\n{body}"),
        )
        .unwrap();
        parse_conanfile_py(&conanfile)
            .unwrap()
            .iter()
            .map(|(name, version)| format!("{name}/{version}"))
            .collect()
    }

    #[test]
    fn test_parse_conanfile_py_requirements_method() {
        let body = r#"    def requirements(self):
        self.requires ("readline/8.1.2")
        self.requires('zlib/1.2.13@', transitive_headers=True)
        # self.requires("commented/1.0")
        if self.settings.os == "Linux":
            self.requires("zlib/1.2.13")
        self.requires(
            "fmt/10.2.1",
            force=True,
        )

    def build_requirements(self):
        self.tool_requires("cmake/3.27.1")
"#;
        assert_eq!(
            conanfile_py_dependencies(body),
            ["readline/8.1.2", "zlib/1.2.13", "fmt/10.2.1"]
        );
    }

    #[test]
    fn test_parse_conan_project_strips_recipe_revision() {
        let temp_dir = TempDir::new().unwrap();
        let txt = temp_dir.path().join("conanfile.txt");
        fs::write(
            &txt,
            "[requires]\nreadline/8.2#1234567890abcdef\nzlib/1.3.1@user/channel#abcdef\nfmt/10.2.1 # pinned\n",
        )
        .unwrap();
        let expected = [("readline", "8.2"), ("zlib", "1.3.1"), ("fmt", "10.2.1")]
            .map(|(name, version)| (name.to_string(), version.to_string()));
        assert_eq!(parse_conanfile_txt(&txt).unwrap(), expected);

        for body in [
            "    requires = \"readline/8.2#1234567890abcdef\", \"zlib/1.3.1@user/channel#abcdef\"\n",
            "    def requirements(self):\n        self.requires(\"readline/8.2#1234567890abcdef\")\n        self.requires(\"zlib/1.3.1@user/channel#abcdef\")\n",
        ] {
            assert_eq!(
                conanfile_py_dependencies(body),
                ["readline/8.2", "zlib/1.3.1"],
                "{body}"
            );
        }
    }

    #[test]
    fn test_parse_conanfile_py_requires_attribute() {
        for body in [
            "    requires = [\"zlib/1.2.13\", \"fmt/10.2.1\"]\n",
            "    requires = [\n        \"zlib/1.2.13\",\n        # \"old/1.0\",\n        'fmt/10.2.1',\n    ]\n",
            "    requires = (\"zlib/1.2.13\", \"fmt/10.2.1\")\n",
            "    requires = \"zlib/1.2.13\", \"fmt/10.2.1\"\n    generators = \"CMakeDeps\"\n",
            "    build_requires = [\"cmake/3.27.1\"]\n    requires = [\"zlib/1.2.13\", \"fmt/10.2.1\"]\n",
        ] {
            assert_eq!(
                conanfile_py_dependencies(body),
                ["zlib/1.2.13", "fmt/10.2.1"],
                "{body}"
            );
        }
        assert_eq!(
            conanfile_py_dependencies("    requires = \"zlib/1.2.13\"\n"),
            ["zlib/1.2.13"]
        );
    }

    #[test]
    fn test_parse_conanfile_py_requires_with_other_items() {
        for body in [
            "    requires = [\"zlib/1.2.13\", EXTRA, \"readline/8.1.2\"]\n",
            "    requires = [f\"zlib/{V}\", \"readline/8.1.2\"]\n",
            "    requires = [\"zlib/%s\" % V, \"readline/8.1.2\"]\n",
            "    requires = [(\"readline/8.1.2\", \"private\"), \"zlib/1.2.13\"]\n",
            "    requires = ((\"readline/8.1.2\", \"private\"), \"zlib/1.2.13\")\n",
        ] {
            let dependencies = conanfile_py_dependencies(body);
            assert!(
                dependencies.contains(&"readline/8.1.2".to_string()),
                "{body}{dependencies:?}"
            );
        }
    }

    #[test]
    fn test_parse_conanfile_py_computed_versions() {
        for (reference, expected) in [
            (r#"f"fmt/{FMT_VERSION}""#, Some("fmt/Unknown")),
            (r#"f'fmt/{FMT_VERSION}@user/stable'"#, Some("fmt/Unknown")),
            (r#"f"fmt/{VERSIONS['fmt']}""#, Some("fmt/Unknown")),
            (r#"f"fmt/[>={FMT_MIN} <11]""#, Some("fmt/Unknown")),
            (r#""fmt/{}".format(FMT_VERSION)"#, Some("fmt/Unknown")),
            (r#""fmt/%s" % FMT_VERSION"#, Some("fmt/Unknown")),
            (r#""fmt/" + FMT_VERSION"#, Some("fmt/Unknown")),
            // Nothing is computed in these.
            (r#"f"fmt/10.2.1""#, Some("fmt/10.2.1")),
            (
                r#""fmt/10.2.1" if NEW else "fmt/9.1.0""#,
                Some("fmt/10.2.1"),
            ),
            (r#"f"fmt/[>=10 <11]""#, Some("fmt/[>=10 <11]")),
            // The name is not in the text.
            (r#"f"{NAME}/10.2.1""#, None),
            (r#""%s/%s" % (NAME, FMT_VERSION)"#, None),
        ] {
            for body in [
                format!("    def requirements(self):\n        self.requires({reference}, force=True)\n        self.requires(\"zlib/1.3.1\")\n"),
                format!("    def requirements(self):\n        self.requires(\n            {reference}\n        )\n        self.requires(\"zlib/1.3.1\")\n"),
                format!("    requires = [{reference}, \"zlib/1.3.1\"]\n"),
                format!("    requires = {reference}, \"zlib/1.3.1\"\n"),
            ] {
                let expected: Vec<&str> = expected.into_iter().chain(["zlib/1.3.1"]).collect();
                assert_eq!(conanfile_py_dependencies(&body), expected, "{body}");
            }
        }
    }

    #[test]
    fn test_parse_conanfile_py_self_version() {
        let requirements =
            "    def requirements(self):\n        self.requires(f\"core/{self.version}\")\n";
        assert_eq!(
            conanfile_py_dependencies(&format!("    version = \"1.4.0\"\n\n{requirements}")),
            ["core/1.4.0"]
        );
        // `set_version()` or the command line gives the version.
        assert_eq!(conanfile_py_dependencies(requirements), ["core/Unknown"]);
    }

    #[test]
    fn test_parse_cmake_dependencies() {
        let temp_dir = TempDir::new().unwrap();
        let cmake_file = temp_dir.path().join("CMakeLists.txt");

        fs::write(
            &cmake_file,
            r#"cmake_minimum_required(VERSION 3.14)
project(TestProject)

include(FetchContent)
FetchContent_Declare(json
    URL https://github.com/nlohmann/json/releases/download/v3.10.5/json.tar.xz)
FetchContent_MakeAvailable(json)

find_package(Boost 1.70 REQUIRED COMPONENTS system filesystem)
find_package(OpenSSL REQUIRED)
"#,
        )
        .unwrap();

        let config = FeludaConfig::default();
        let result = parse_cmake_dependencies(temp_dir.path(), &config).unwrap();

        assert!(!result.is_empty());
        assert!(result.iter().any(|(name, _)| name == "json"));
        assert!(result
            .iter()
            .any(|(name, version)| name == "Boost" && version == "1.70"));
        assert!(result.iter().any(|(name, _)| name == "OpenSSL"));
    }

    #[test]
    fn test_analyze_cpp_licenses_empty() {
        let temp_dir = TempDir::new().unwrap();
        let dummy_file = temp_dir.path().join("dummy");
        fs::write(&dummy_file, "").unwrap();

        let config = FeludaConfig::default();
        let result = analyze_cpp_licenses(dummy_file.to_str().unwrap(), &config, false);

        // Should be empty since no build files exist
        assert!(result.is_empty());
    }

    #[test]
    fn test_parse_conan_recipe_licenses_variants() {
        let single_double = r#"
class ReadlineConan(ConanFile):
    name = "readline"
    license = "GPL-3.0-only"
"#;
        assert_eq!(
            parse_conan_recipe_licenses(single_double),
            Some("GPL-3.0-only".to_string())
        );

        let single_quote_with_comment = r#"
class FooConan(ConanFile):
    # license = "Wrong-1.0"
    license = 'MIT'  # inline comment with "Fake-1.0"
"#;
        assert_eq!(
            parse_conan_recipe_licenses(single_quote_with_comment),
            Some("MIT".to_string())
        );

        let tuple_single_line = r#"
class CairoConan(ConanFile):
    license = ("LGPL-2.1-only", "MPL-1.1")
"#;
        assert_eq!(
            parse_conan_recipe_licenses(tuple_single_line),
            Some("LGPL-2.1-only AND MPL-1.1".to_string())
        );

        let list_multiline_with_comments_and_utf8 = r#"
class MultiConan(ConanFile):
    """Docstring mentioning copyright © 2024
    license = "Ignored-In-Docstring"
    """
    license_contents = "Ignored-Attr"
    license = [
        "IJG",
        # "Not-A-License",
        'BSD-3-Clause',
        "Zlib",
        "IJG",
    ]
"#;
        assert_eq!(
            parse_conan_recipe_licenses(list_multiline_with_comments_and_utf8),
            Some("IJG AND BSD-3-Clause AND Zlib".to_string())
        );

        let unparenthesized_tuple = r#"
class UnparenConan(ConanFile):
    license = "MIT OR Apache-2.0", "BSD-3-Clause"
"#;
        assert_eq!(
            parse_conan_recipe_licenses(unparenthesized_tuple),
            Some("(MIT OR Apache-2.0) AND BSD-3-Clause".to_string())
        );

        let missing_or_none = r#"
class NoneConan(ConanFile):
    license = None
"#;
        assert_eq!(parse_conan_recipe_licenses(missing_or_none), None);
    }

    #[test]
    fn test_parse_conan_recipe_requires_variants() {
        let recipe = r#"
class SampleConan(ConanFile):
    """Docstring with self.requires("ignored-doc/1.0") and © utf8"""
    requires = (
        "zlib/1.2.13",
        "openssl/1.1.1k@user/stable",
    )
    tool_requires = ["cmake/3.27.0"]
    build_requires = "ninja/1.11.1"

    def requirements(self):
        # self.requires("commented/1.0")
        self.requires("termcap/1.3.1")
        self.requires(
            'ncurses/6.4#abcdef123',
            transitive_headers=True,
            options={"key": "not/a/dep"},
        )
        self.requires(f"dynamic/{self.version}")
        self.requires("termcap/1.3.1")
        self.tool_requires("nasm/2.15.05")
        self.test_requires("gtest/1.14.0")

    def package_info(self):
        self.cpp_info.components["ssl"].requires = ["crypto"]
        msg = 'self.requires("inside-string/1.0")'
"#;
        assert_eq!(
            parse_conan_recipe_requires(recipe),
            vec![
                ("zlib".to_string(), "1.2.13".to_string()),
                ("openssl".to_string(), "1.1.1k".to_string()),
                ("termcap".to_string(), "1.3.1".to_string()),
                ("ncurses".to_string(), "6.4".to_string()),
                ("dynamic".to_string(), "1.2.3".to_string()),
            ]
        );
    }

    #[test]
    fn test_parse_conan_recipe_requires_computed_versions() {
        // Most of these are from recipes on Conan Center.
        for (argument, expected) in [
            (r#"f"oatpp/{self.version}""#, Some(("oatpp", "1.2.3"))),
            (r#"F'oatpp/{self.version}'"#, Some(("oatpp", "1.2.3"))),
            (
                r#"f"oatpp/{self.version}@user/stable""#,
                Some(("oatpp", "1.2.3")),
            ),
            (
                r#""magnum/{}".format(self.version)"#,
                Some(("magnum", "1.2.3")),
            ),
            (r#"f"qt/[>=5.15 <7]""#, Some(("qt", "[>=5.15 <7]"))),
            (r#"f"boost/1.85.0""#, Some(("boost", "1.85.0"))),
            (r#"f"fmt/{fmt_version}""#, Some(("fmt", "Unknown"))),
            (
                r#"f"bx/{self._bx_version[self.version]}""#,
                Some(("bx", "Unknown")),
            ),
            (
                r#"f"abseil/[>={abseil_lower_bound} <=20250127.0]""#,
                Some(("abseil", "Unknown")),
            ),
            (
                r#""spirv-headers/{}".format(self._spirv_headers_version)"#,
                Some(("spirv-headers", "Unknown")),
            ),
            (r#""fmt/" + fmt_version"#, Some(("fmt", "Unknown"))),
            (r#""fmt/%s" % fmt_version"#, Some(("fmt", "Unknown"))),
            // The name is not in the text.
            ("fmt_ref", None),
            (r#"f"{name}/{self.version}""#, None),
            (r#""{}/{}".format(name, self.version)"#, None),
        ] {
            let recipe = format!(
                "class SampleConan(ConanFile):\n    def requirements(self):\n        \
                 self.requires({argument}, transitive_headers=True)\n        \
                 self.requires(\n            {argument},\n        )\n"
            );
            let expected: Vec<(String, String)> = expected
                .into_iter()
                .map(|(name, version)| (name.to_string(), version.to_string()))
                .collect();
            assert_eq!(parse_conan_recipe_requires(&recipe), expected, "{argument}");
        }

        let switched_off = r#"
class SampleConan(ConanFile):
    default_options = {"with_fmt": False}

    def requirements(self):
        if self.options.with_fmt:
            self.requires(f"fmt/{fmt_version}")
            self.requires(f"oatpp/{self.version}")
"#;
        assert!(parse_conan_recipe_requires(switched_off).is_empty());
    }

    #[test]
    fn test_parse_conan_recipe_requires_respects_default_options() {
        // Real-world libcurl-style options: `with_ssl="openssl"` and `with_zlib=True` on,
        // `wolfssl`, `libidn2`, `libpsl`, `brotli` off by default.
        let libcurl_like = r#"
class LibcurlConan(ConanFile):
    name = "libcurl"
    license = "curl"
    default_options = {
        "shared": False,
        "fPIC": True,
        "with_ssl": "openssl",
        "with_zlib": True,
        "with_brotli": False,
        "with_libpsl": False,
        "with_libidn": False,
    }

    def requirements(self):
        if self.options.with_ssl == "openssl":
            self.requires("openssl/3.2.1")
        elif self.options.with_ssl == "wolfssl":
            self.requires("wolfssl/5.6.6")
        else:
            self.requires("fallback-ssl/1.0.0")
        if self.options.with_zlib:
            self.requires("zlib/1.3.1")
        if self.options.with_brotli:
            self.requires("brotli/1.1.0")
        if self.options.get_safe("with_libpsl"):
            self.requires("libpsl/0.21.1")
        if self.options.with_libidn:
            self.requires("libidn2/2.3.0")
        if self.settings.os == "Linux":
            self.requires("linux-helper/1.0.0")
        if self.options.with_libidn and self.settings.os == "Linux":
            self.requires("off-and-linux/1.0.0")
        if self.options.with_zlib and self.settings.os == "Linux":
            self.requires("on-and-linux/1.0.0")
        if not self.options.with_brotli:
            self.requires("no-brotli-fallback/1.0.0")
        if self.options.get_safe("unknown_option"):
            self.requires("unknown-opt-dep/1.0.0")
"#;
        assert_eq!(
            parse_conan_recipe_requires(libcurl_like),
            vec![
                ("openssl".to_string(), "3.2.1".to_string()),
                ("zlib".to_string(), "1.3.1".to_string()),
                ("linux-helper".to_string(), "1.0.0".to_string()),
                ("on-and-linux".to_string(), "1.0.0".to_string()),
                ("no-brotli-fallback".to_string(), "1.0.0".to_string()),
                ("unknown-opt-dep".to_string(), "1.0.0".to_string()),
            ]
        );

        // Readline-style `if` / `elif` on a string option: `termcap` on, `ncurses` off.
        let readline_like = r#"
class ReadlineConan(ConanFile):
    name = "readline"
    license = "GPL-3.0-only"
    default_options = {
        "shared": False,
        "with_library": "termcap",
    }

    def requirements(self):
        if self.options.with_library == "termcap":
            self.requires("termcap/1.3.1")
        elif self.options.with_library == "curses":
            self.requires("ncurses/6.4", transitive_headers=True, transitive_libs=True)
"#;
        assert_eq!(
            parse_conan_recipe_requires(readline_like),
            vec![("termcap".to_string(), "1.3.1".to_string())]
        );

        // Nested conditionals, `in`, inline `if`, and unknown outer + false inner.
        let nested_and_inline = r#"
class ComplexConan(ConanFile):
    default_options = {
        "backend": "vulkan",
        "with_extra": False,
        "with_core": True,
    }

    def requirements(self):
        if self.settings.os in ["Linux", "FreeBSD"]:
            if self.options.with_extra:
                self.requires("skipped-nested/1.0")
            if self.options.with_core:
                self.requires("kept-nested/1.0")
        if self.options.backend in ("opengl", "directx"):
            self.requires("wrong-backend/1.0")
        elif self.options.backend in ("vulkan", "metal"):
            self.requires("vulkan-loader/1.3.268")
        if self.options.with_extra: self.requires("skipped-inline/1.0")
        if self.options.with_core: self.requires("kept-inline/1.0")
"#;
        assert_eq!(
            parse_conan_recipe_requires(nested_and_inline),
            vec![
                ("kept-nested".to_string(), "1.0".to_string()),
                ("vulkan-loader".to_string(), "1.3.268".to_string()),
                ("kept-inline".to_string(), "1.0".to_string()),
            ]
        );
    }

    #[test]
    fn test_conan_center_v2_stub_license_and_transitive() {
        use std::io::{BufRead, BufReader, Write};
        use std::net::TcpListener;
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::sync::Arc;
        use std::thread;

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let hits = Arc::new(AtomicUsize::new(0));
        let hits_server = Arc::clone(&hits);

        let handle = thread::spawn(move || {
            for stream in listener.incoming().flatten() {
                let mut stream = stream;
                let mut reader = BufReader::new(stream.try_clone().unwrap());
                let mut req_line = String::new();
                if reader.read_line(&mut req_line).is_err() {
                    break;
                }
                loop {
                    let mut line = String::new();
                    match reader.read_line(&mut line) {
                        Ok(0) => break,
                        Ok(_) if line == "\r\n" || line == "\n" => break,
                        Ok(_) => {}
                        Err(_) => break,
                    }
                }
                let path = req_line.split_whitespace().nth(1).unwrap_or("");
                if path == "/__shutdown" {
                    let _ = write!(
                        stream,
                        "HTTP/1.1 200 OK\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                    );
                    break;
                }
                hits_server.fetch_add(1, Ordering::SeqCst);

                let (status, content_type, body) = match path {
                    "/v2/conans/readline/8.1.2/_/_/latest" => (
                        "200 OK",
                        "application/json",
                        r#"{"revision":"rev_readline","time":"2026-01-01T00:00:00Z"}"#,
                    ),
                    "/v2/conans/readline/8.1.2/_/_/revisions/rev_readline/files/conanfile.py" => (
                        "200 OK",
                        "text/plain",
                        "class ReadlineConan(ConanFile):\n    license = \"GPL-3.0-only\"\n    def requirements(self):\n        self.requires(\"termcap/1.3.1\")\n",
                    ),
                    "/v2/conans/cairo/1.18.0/_/_/latest" => (
                        "200 OK",
                        "application/json",
                        r#"{"revision":"rev_cairo"}"#,
                    ),
                    "/v2/conans/cairo/1.18.0/_/_/revisions/rev_cairo/files/conanfile.py" => (
                        "200 OK",
                        "text/plain",
                        "class CairoConan(ConanFile):\n    license = (\"LGPL-2.1-only\", \"MPL-1.1\")\n",
                    ),
                    _ => ("404 Not Found", "text/plain", ""),
                };

                let _ = write!(
                    stream,
                    "HTTP/1.1 {status}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = stream.flush();
            }
        });

        let base = format!("http://{addr}/");

        // Transitive lookup populates cache; subsequent license lookup reuses it (2 HTTP requests total).
        let transitive = resolve_conan_transitive_at(&base, "readline", "8.1.2", &[]);
        assert_eq!(
            transitive,
            vec![("termcap".to_string(), "1.3.1".to_string())]
        );
        let hits_after_transitive = hits.load(Ordering::SeqCst);
        assert_eq!(hits_after_transitive, 2);

        let license = fetch_license_from_conan_center_at(&base, "readline", "8.1.2");
        assert_eq!(license, "GPL-3.0-only");
        assert_eq!(hits.load(Ordering::SeqCst), hits_after_transitive);

        // Multi-license tuple reports every license.
        assert_eq!(
            fetch_license_from_conan_center_at(&base, "cairo", "1.18.0"),
            "LGPL-2.1-only AND MPL-1.1"
        );

        // Unknown package/version falls back to Unknown.
        assert_eq!(
            fetch_license_from_conan_center_at(&base, "missing", "9.9.9"),
            "Unknown license (conan: missing)"
        );

        // Invalid path segments never hit the network and fall back to Unknown.
        let hits_before_invalid = hits.load(Ordering::SeqCst);
        assert_eq!(
            fetch_license_from_conan_center_at(&base, "zlib", "../etc"),
            "Unknown license (conan: zlib)"
        );
        assert_eq!(hits.load(Ordering::SeqCst), hits_before_invalid);

        let _ = crate::http_stats::get(&format!("http://{addr}/__shutdown"));
        let _ = handle.join();
    }

    #[test]
    fn test_conan_version_range_matching() {
        let versions = vec![
            "1.2.1".to_string(),
            "1.2.9".to_string(),
            "1.3.0".to_string(),
            "1.4.9".to_string(),
            "1.5.0".to_string(),
            "1.5.8".to_string(),
            "1.6.0".to_string(),
            "2.2".to_string(),
            "2.78.0".to_string(),
            "2.80.1".to_string(),
            "3.0.0".to_string(),
            "8.0.0".to_string(),
            "8.1.2".to_string(),
            "8.2".to_string(),
            "9.0".to_string(),
            "11.5.0".to_string(),
            "12.0.1".to_string(),
            "13.2.0".to_string(),
        ];
        assert_eq!(
            resolve_conan_range_from_versions("[>=8.1 <9]", &versions).as_deref(),
            Some("8.2")
        );
        assert_eq!(
            resolve_conan_range_from_versions("[^2.78]", &versions).as_deref(),
            Some("2.80.1")
        );
        assert_eq!(
            resolve_conan_range_from_versions("[~1.5]", &versions).as_deref(),
            Some("1.5.8")
        );
        assert_eq!(
            resolve_conan_range_from_versions("[>=11.1 <12.0 || >=12.1 <14]", &versions).as_deref(),
            Some("13.2.0")
        );
        // Trailing zeros: 2.2 matches =2.2.0 and bare 2.2.0.
        assert_eq!(
            resolve_conan_range_from_versions("[=2.2.0]", &versions).as_deref(),
            Some("2.2")
        );
        assert_eq!(
            resolve_conan_range_from_versions("[2.2.0]", &versions).as_deref(),
            Some("2.2")
        );
        // Wildcard range: 1.2.* matches 1.2.9 and excludes 1.3.0.
        assert_eq!(
            resolve_conan_range_from_versions("[1.2.*]", &versions).as_deref(),
            Some("1.2.9")
        );
        assert_eq!(
            resolve_conan_range_from_versions("[>=99.0]", &versions),
            None
        );

        // Versions containing letters compare numerically for digits, lexicographically otherwise.
        let openssl_versions = vec![
            "1.1.1t".to_string(),
            "1.1.1w".to_string(),
            "3.0.12".to_string(),
        ];
        assert_eq!(
            resolve_conan_range_from_versions("[>=1.1 <3]", &openssl_versions).as_deref(),
            Some("1.1.1w")
        );
        let libjpeg_versions = vec!["9e".to_string(), "9f".to_string()];
        assert_eq!(
            resolve_conan_range_from_versions("[>=9e]", &libjpeg_versions).as_deref(),
            Some("9f")
        );
        let cci_versions = vec![
            "1.0.0".to_string(),
            "99.0".to_string(),
            "cci.20240101".to_string(),
            "cci.20240501".to_string(),
        ];
        assert_eq!(
            resolve_conan_range_from_versions("[>=cci.20240224]", &cci_versions).as_deref(),
            Some("cci.20240501")
        );
        assert_eq!(
            resolve_conan_range_from_versions("[>=99.0]", &cci_versions).as_deref(),
            Some("cci.20240501")
        );
    }

    #[test]
    fn test_conan_version_range_stub_server_and_cache() {
        use std::io::{BufRead, BufReader, Write};
        use std::net::TcpListener;
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::sync::Arc;
        use std::thread;

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let search_hits = Arc::new(AtomicUsize::new(0));
        let search_hits_server = Arc::clone(&search_hits);

        let handle = thread::spawn(move || {
            for stream in listener.incoming().flatten() {
                let mut stream = stream;
                let mut reader = BufReader::new(stream.try_clone().unwrap());
                let mut req_line = String::new();
                if reader.read_line(&mut req_line).is_err() {
                    break;
                }
                loop {
                    let mut line = String::new();
                    match reader.read_line(&mut line) {
                        Ok(0) => break,
                        Ok(_) if line == "\r\n" || line == "\n" => break,
                        Ok(_) => {}
                        Err(_) => break,
                    }
                }
                let path = req_line.split_whitespace().nth(1).unwrap_or("");
                if path == "/__shutdown" {
                    let _ = write!(
                        stream,
                        "HTTP/1.1 200 OK\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                    );
                    break;
                }
                if path.starts_with("/v2/conans/search?q=readline/") {
                    search_hits_server.fetch_add(1, Ordering::SeqCst);
                }

                let (status, content_type, body) = match path {
                    "/v2/conans/search?q=readline/*" => (
                        "200 OK",
                        "application/json",
                        r#"{"results":["readline/8.0","readline/8.1.2","readline/8.2","readline/9.0"]}"#,
                    ),
                    "/v2/conans/search?q=termcap/*" => (
                        "200 OK",
                        "application/json",
                        r#"{"results":["termcap/1.3.0","termcap/1.3.1"]}"#,
                    ),
                    "/v2/conans/readline/8.2/_/_/latest" => (
                        "200 OK",
                        "application/json",
                        r#"{"revision":"rev_rl_82"}"#,
                    ),
                    "/v2/conans/readline/8.2/_/_/revisions/rev_rl_82/files/conanfile.py" => (
                        "200 OK",
                        "text/plain",
                        "class Readline(ConanFile):\n    license = \"GPL-3.0-only\"\n    default_options = {\"with_termcap\": True}\n    def requirements(self):\n        if self.options.with_termcap:\n            self.requires(\"termcap/[>=1.3 <2]\")\n",
                    ),
                    _ => ("404 Not Found", "text/plain", ""),
                };

                let _ = write!(
                    stream,
                    "HTTP/1.1 {status}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = stream.flush();
            }
        });

        let base = format!("http://{addr}");

        // Direct range resolves to highest match (8.2) and transitive range resolves too.
        assert_eq!(
            resolve_conan_version_at(&base, "readline", "[>=8.1 <9]"),
            "8.2"
        );
        assert_eq!(
            fetch_license_from_conan_center_at(&base, "readline", "[>=8.1 <9]"),
            "GPL-3.0-only"
        );
        assert_eq!(
            resolve_conan_transitive_at(&base, "readline", "[>=8.1 <9]", &[]),
            vec![("termcap".to_string(), "1.3.1".to_string())]
        );
        // Project option targeting the resolved version (readline/8.2) disables termcap.
        let opts = parse_conanfile_txt_options("[options]\nreadline/8.2:with_termcap=False\n");
        assert_eq!(
            resolve_conan_transitive_at(&base, "readline", "[>=8.1 <9]", &opts),
            Vec::<(String, String)>::new()
        );
        // Version search endpoint hit only ONCE for readline across all lookups.
        assert_eq!(search_hits.load(Ordering::SeqCst), 1);

        // Unmatched range preserves the range string and returns Unknown.
        assert_eq!(
            resolve_conan_version_at(&base, "readline", "[>=99.0]"),
            "[>=99.0]"
        );
        assert_eq!(
            fetch_license_from_conan_center_at(&base, "readline", "[>=99.0]"),
            "Unknown license (conan: readline)"
        );

        let _ = crate::http_stats::get(&format!("{base}/__shutdown"));
        let _ = handle.join();
    }

    #[test]
    fn test_conan_project_options_override_recipe_defaults() {
        use std::io::{BufRead, BufReader, Write};
        use std::net::TcpListener;
        use std::thread;

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();

        let libcurl_recipe = r#"
class LibcurlConan(ConanFile):
    license = "curl"
    default_options = {
        "with_ssl": "openssl",
        "with_zlib": True,
    }
    def requirements(self):
        if self.options.with_ssl == "openssl":
            self.requires("openssl/3.2.1")
        elif self.options.with_ssl == "wolfssl":
            self.requires("wolfssl/5.6.6")
        if self.options.with_zlib:
            self.requires("zlib/1.3.1")
"#;

        let handle = thread::spawn(move || {
            for stream in listener.incoming().flatten() {
                let mut stream = stream;
                let mut reader = BufReader::new(stream.try_clone().unwrap());
                let mut req_line = String::new();
                if reader.read_line(&mut req_line).is_err() {
                    break;
                }
                loop {
                    let mut line = String::new();
                    match reader.read_line(&mut line) {
                        Ok(0) => break,
                        Ok(_) if line == "\r\n" || line == "\n" => break,
                        Ok(_) => {}
                        Err(_) => break,
                    }
                }
                let path = req_line.split_whitespace().nth(1).unwrap_or("");
                if path == "/__shutdown" {
                    let _ = write!(
                        stream,
                        "HTTP/1.1 200 OK\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                    );
                    break;
                }

                let (status, content_type, body) = match path {
                    "/v2/conans/libcurl/8.6.0/_/_/latest" => (
                        "200 OK",
                        "application/json",
                        r#"{"revision":"rev_libcurl"}"#,
                    ),
                    "/v2/conans/libcurl/8.6.0/_/_/revisions/rev_libcurl/files/conanfile.py" => {
                        ("200 OK", "text/plain", libcurl_recipe)
                    }
                    "/v2/conans/wolfssl/5.6.6/_/_/latest" => (
                        "200 OK",
                        "application/json",
                        r#"{"revision":"rev_wolfssl"}"#,
                    ),
                    "/v2/conans/wolfssl/5.6.6/_/_/revisions/rev_wolfssl/files/conanfile.py" => (
                        "200 OK",
                        "text/plain",
                        "class WolfsslConan(ConanFile):\n    license = \"GPL-2.0-or-later\"\n",
                    ),
                    _ => ("404 Not Found", "text/plain", ""),
                };

                let _ = write!(
                    stream,
                    "HTTP/1.1 {status}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = stream.flush();
            }
        });

        let base = format!("http://{addr}");

        // conanfile.txt: libcurl/*:with_ssl=wolfssl switches openssl -> wolfssl.
        let txt = "[requires]\nlibcurl/8.6.0\n\n[options]\nlibcurl/*:with_ssl=wolfssl\n";
        let txt_opts = parse_conanfile_txt_options(txt);
        assert_eq!(
            resolve_conan_transitive_at(&base, "libcurl", "8.6.0", &txt_opts),
            vec![
                ("wolfssl".to_string(), "5.6.6".to_string()),
                ("zlib".to_string(), "1.3.1".to_string()),
            ]
        );
        assert_eq!(
            fetch_license_from_conan_center_at(&base, "wolfssl", "5.6.6"),
            "GPL-2.0-or-later"
        );

        // conanfile.py: default_options dict overrides recipe defaults.
        let py = "class App(ConanFile):\n    default_options = {\"libcurl/*:with_ssl\": \"wolfssl\", \"libcurl/*:with_zlib\": False}\n";
        let py_opts = parse_conanfile_py_options(py);
        assert_eq!(
            resolve_conan_transitive_at(&base, "libcurl", "8.6.0", &py_opts),
            vec![("wolfssl".to_string(), "5.6.6".to_string())]
        );

        // Wildcard *:with_zlib=False disables zlib for every package.
        let wildcard_opts = parse_conanfile_txt_options("[options]\n*:with_zlib=False\n");
        assert_eq!(
            resolve_conan_transitive_at(&base, "libcurl", "8.6.0", &wildcard_opts),
            vec![("openssl".to_string(), "3.2.1".to_string())]
        );

        let _ = crate::http_stats::get(&format!("{base}/__shutdown"));
        let _ = handle.join();
    }

    #[test]
    fn test_conan_project_options_last_match_wins() {
        let txt = "[options]\nlibcurl/*:with_ssl=openssl\n*:with_ssl=wolfssl\n";
        let opts = parse_conanfile_txt_options(txt);
        let resolved = project_options_for_package(&opts, "libcurl", "8.6.0");
        assert_eq!(
            resolved.get("with_ssl"),
            Some(&ConanOptionValue::Str("wolfssl".to_string()))
        );
    }

    #[test]
    fn test_conanfile_py_default_options_preserves_order() {
        let py_wolfssl_last = r#"
class App(ConanFile):
    default_options = {"*:with_ssl": "openssl", "lib*/*:with_ssl": "wolfssl"}
"#;
        let opts = parse_conanfile_py_options(py_wolfssl_last);
        let resolved = project_options_for_package(&opts, "libcurl", "8.6.0");
        assert_eq!(
            resolved.get("with_ssl"),
            Some(&ConanOptionValue::Str("wolfssl".to_string()))
        );

        let py_openssl_last = r#"
class App(ConanFile):
    default_options = {"lib*/*:with_ssl": "wolfssl", "*:with_ssl": "openssl"}
"#;
        let opts = parse_conanfile_py_options(py_openssl_last);
        let resolved = project_options_for_package(&opts, "libcurl", "8.6.0");
        assert_eq!(
            resolved.get("with_ssl"),
            Some(&ConanOptionValue::Str("openssl".to_string()))
        );
    }

    #[test]
    fn resolve_cpp_dependencies_visits_each_package_at_its_shortest_depth() {
        // The same graph through a Conan project: fp needs fx, fq needs fr, fr needs fx, fx needs
        // fy. A stack walked fr's fx first and marked it visited at the depth limit, so fy could
        // never be seen.
        let graph: [(&str, &[&str]); 5] = [
            ("fp", &["fx"]),
            ("fq", &["fr"]),
            ("fr", &["fx"]),
            ("fx", &["fy"]),
            ("fy", &[]),
        ];
        let resolve_version = |_name: &str, version: &str| version.to_string();
        let resolve_children =
            |name: &str, _version: &str| -> Result<Vec<(String, String)>, String> {
                Ok(graph
                    .iter()
                    .find(|(package, _)| *package == name)
                    .map(|(_, children)| {
                        children
                            .iter()
                            .map(|child| ((*child).to_string(), "1.0".to_string()))
                            .collect()
                    })
                    .unwrap_or_default())
            };

        for direct in [
            vec![
                ("fp".to_string(), "1.0".to_string()),
                ("fq".to_string(), "1.0".to_string()),
            ],
            vec![
                ("fq".to_string(), "1.0".to_string()),
                ("fp".to_string(), "1.0".to_string()),
            ],
        ] {
            let mut names: Vec<String> =
                resolve_cpp_dependencies_using(&direct, 2, resolve_version, resolve_children)
                    .into_iter()
                    .map(|(name, _)| name)
                    .collect();
            names.sort();
            assert_eq!(names, ["fp", "fq", "fr", "fx", "fy"]);
        }
    }
}
