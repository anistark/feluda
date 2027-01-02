use rayon::prelude::*;
use serde_json::Value;
use std::collections::{BTreeSet, HashMap, HashSet, VecDeque};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Arc, Mutex, OnceLock};
use toml::Value as TomlValue;

use crate::config::FeludaConfig;
use crate::debug::{log, log_debug, log_error, LogLevel};
use crate::licenses::{
    detect_license_from_content, detect_license_in_dir, fetch_licenses_from_github,
    is_license_restrictive, License, LicenseCompatibility, LicenseInfo,
};
use crate::purl::Ecosystem;

/// Represents an environment marker in a Python requirement
/// Environment markers follow PEP 508 and are used to specify conditional dependencies
/// Examples: "python_version < '3.8'", "sys_platform == 'win32'", "os_name == 'nt' and python_version >= '3.6'"
#[derive(Debug, Clone, PartialEq)]
pub struct EnvironmentMarker {
    /// The raw marker string
    pub raw: String,
    /// Parsed marker components (simplified representation)
    pub components: Vec<MarkerComponent>,
}

/// A single marker component (variable, operator, value)
#[derive(Debug, Clone, PartialEq)]
pub struct MarkerComponent {
    pub variable: String,
    pub operator: String,
    pub value: String,
}

impl EnvironmentMarker {
    /// Parse an environment marker string from a PEP 508 requirement
    /// Returns Some(marker) if marker exists, None if no marker or parsing fails gracefully
    fn parse(marker_str: &str) -> Option<Self> {
        let marker_str = marker_str.trim();
        if marker_str.is_empty() {
            return None;
        }

        let raw = marker_str.to_string();
        let components = parse_marker_components(marker_str);

        Some(EnvironmentMarker { raw, components })
    }

    /// Get a human-readable description of what environments this marker applies to
    pub fn describe(&self) -> String {
        if self.components.is_empty() {
            return self.raw.clone();
        }

        let mut descriptions = Vec::new();
        for component in &self.components {
            descriptions.push(format!(
                "{} {} '{}'",
                component.variable, component.operator, component.value
            ));
        }

        descriptions.join(" and ")
    }

    /// Check if this marker applies to a specific environment
    /// For now, we assume all markers apply (conservative approach)
    /// In production, you'd evaluate against actual environment
    #[allow(dead_code)]
    pub fn applies_to_environment(&self) -> bool {
        // Conservative approach: include all requirements regardless of markers
        // This ensures we don't miss license dependencies for specific environments
        true
    }
}

/// Parse environment marker components from a marker string
/// Supports markers like:
/// - "python_version < '3.8'"
/// - "sys_platform == 'win32'"
/// - "python_version >= '3.6' and os_name == 'nt'"
fn parse_marker_components(marker_str: &str) -> Vec<MarkerComponent> {
    let mut components = Vec::new();

    // Split by "and" operator for multiple conditions
    let conditions: Vec<&str> = marker_str.split(" and ").collect();

    for condition in conditions {
        let condition = condition.trim();

        // Try to parse each condition as a marker component
        // Format: variable operator 'value' or variable operator "value"
        let operators = vec!["!=", "==", "<=", ">=", "<", ">", "in", "not"];

        for op in operators {
            if let Some(parts) = condition.split_once(op) {
                let variable = parts.0.trim().to_string();
                let value_part = parts.1.trim();

                // Remove quotes from value
                let value = value_part.trim_matches('\'').trim_matches('"').to_string();

                if !variable.is_empty() && !value.is_empty() {
                    components.push(MarkerComponent {
                        variable,
                        operator: op.to_string(),
                        value,
                    });
                    break;
                }
            }
        }
    }

    components
}

/// Analyze the licenses of Python dependencies with transitive resolution
pub fn analyze_python_licenses(
    package_file_path: &str,
    config: &FeludaConfig,
    no_local: bool,
) -> Vec<LicenseInfo> {
    let mut licenses = Vec::new();
    log(
        LogLevel::Info,
        &format!("Analyzing Python dependencies from: {package_file_path}"),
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

    let project_root = Path::new(package_file_path)
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .map(Path::to_path_buf)
        .unwrap_or_else(|| PathBuf::from("."));

    // Check if it's a pyproject.toml file
    if package_file_path.ends_with("pyproject.toml") {
        crate::unreadable::check(&project_root.join("uv.lock"));
        let attribution = build_uv_workspace_attribution(&project_root, package_file_path);
        if !attribution.is_empty() {
            log(
                LogLevel::Info,
                &format!(
                    "Built uv workspace attribution for {} unique deps across members",
                    attribution.len()
                ),
            );
        }

        match fs::read_to_string(package_file_path) {
            Ok(content) => match toml::from_str::<TomlValue>(&content) {
                Ok(toml_config) => {
                    let mut direct_deps = extract_pep508_deps_from_toml(&toml_config);
                    let is_workspace = is_uv_workspace_root(&toml_config);

                    if is_workspace {
                        let member_dirs =
                            collect_uv_workspace_member_dirs(&project_root, &toml_config);
                        log(
                            LogLevel::Info,
                            &format!(
                                "uv workspace detected; merging deps from {} members",
                                member_dirs.len()
                            ),
                        );
                        for member_dir in &member_dirs {
                            let member_pyproject = member_dir.join("pyproject.toml");
                            if !member_pyproject.exists() {
                                continue;
                            }
                            crate::unreadable::check(&member_pyproject);
                            if let Ok(c) = fs::read_to_string(&member_pyproject) {
                                if let Ok(member_toml) = toml::from_str::<TomlValue>(&c) {
                                    let extra = extract_pep508_deps_from_toml(&member_toml);
                                    log(
                                        LogLevel::Info,
                                        &format!(
                                            "Member {} contributed {} direct deps",
                                            member_dir.display(),
                                            extra.len()
                                        ),
                                    );
                                    direct_deps.extend(extra);
                                }
                            }
                        }

                        let mut seen = HashSet::new();
                        direct_deps.retain(|(n, _)| seen.insert(n.clone()));
                    }

                    if direct_deps.is_empty() {
                        if is_workspace {
                            log(LogLevel::Warn, "uv workspace has no member dependencies");
                        } else if toml_config
                            .as_table()
                            .and_then(|t| t.get("project"))
                            .is_none()
                        {
                            log(
                                LogLevel::Warn,
                                "No 'project' section found in pyproject.toml",
                            );
                        } else {
                            log(
                                LogLevel::Warn,
                                "Failed to find dependencies in pyproject.toml",
                            );
                        }
                    } else {
                        log(
                            LogLevel::Info,
                            &format!("Found {} direct Python dependencies", direct_deps.len()),
                        );
                        log_debug("Direct dependencies", &direct_deps);

                        // Try to resolve all dependencies (direct + transitive) using uv or fallback to PyPI
                        let max_depth = config.dependencies.max_depth;
                        log(
                            LogLevel::Info,
                            &format!("Using max dependency depth: {max_depth}"),
                        );
                        let all_deps = resolve_python_dependencies(
                            Some(direct_deps),
                            package_file_path,
                            max_depth,
                        );

                        licenses.extend(lookup_python_licenses(
                            all_deps,
                            &project_root,
                            &attribution,
                            &known_licenses,
                            config,
                            no_local,
                        ));
                    }
                }
                Err(err) => {
                    log_error("Failed to parse pyproject.toml", &err);
                }
            },
            Err(err) => {
                log_error("Failed to read pyproject.toml file", &err);
            }
        }
    } else {
        log(LogLevel::Info, "Processing requirements.txt format");

        let all_deps =
            resolve_python_dependencies(None, package_file_path, config.dependencies.max_depth);
        licenses.extend(lookup_python_licenses(
            all_deps,
            &project_root,
            &HashMap::new(),
            &known_licenses,
            config,
            no_local,
        ));
    }

    log(
        LogLevel::Info,
        &format!("Found {} Python dependencies with licenses", licenses.len()),
    );
    licenses
}

/// Look up each package's license on the shared lookup pool, keeping the order of `deps`.
/// `attribution` names the uv workspace members that declare a package, when there are any.
fn lookup_python_licenses(
    deps: Vec<(String, String)>,
    project_dir: &Path,
    attribution: &HashMap<String, BTreeSet<String>>,
    known_licenses: &HashMap<String, License>,
    config: &FeludaConfig,
    no_local: bool,
) -> Vec<LicenseInfo> {
    // Listed once for the whole list: each listing spawns `python3` and `python`.
    let site_packages = if no_local || !deps.iter().any(|(name, _)| is_valid_pypi_name(name)) {
        Vec::new()
    } else {
        get_python_site_packages_paths()
    };

    crate::languages::with_lookup_pool(config, || {
        deps.into_par_iter()
            .map(|(name, version)| {
                log(
                    LogLevel::Info,
                    &format!("Processing dependency: {name} ({version})"),
                );

                let license = if is_valid_pypi_name(&name) {
                    Some(fetch_license_for_python_package(
                        &site_packages,
                        &name,
                        &version,
                    ))
                } else {
                    Some(resolve_non_pypi_python_license(
                        project_dir,
                        &name,
                        no_local,
                    ))
                };
                let is_restrictive =
                    is_license_restrictive(&license, known_licenses, config.strict);

                if is_restrictive {
                    log(
                        LogLevel::Warn,
                        &format!("Restrictive license found: {license:?} for {name}"),
                    );
                }

                let sub_project = attribution
                    .get(&name)
                    .map(|members| members.iter().cloned().collect::<Vec<_>>().join(", "));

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
                    ecosystem: Ecosystem::Pypi,
                    sub_project,
                    qualifiers: Default::default(),
                    stated_license: None,
                }
            })
            .collect()
    })
}

/// Whether `name` is a valid PEP 508 Python distribution name.
///
/// Distribution names contain only ASCII letters, digits, `.`, `-`, and `_`,
/// starting and ending with a letter or digit. Local paths (`./unidecode`,
/// `unidecode/`, `libs/../unidecode`, `.`), URLs, and variable paths are not
/// valid names and must never be looked up on PyPI or in site-packages.
fn is_valid_pypi_name(name: &str) -> bool {
    let bytes = name.as_bytes();
    let Some((&first, &last)) = bytes.first().zip(bytes.last()) else {
        return false;
    };
    first.is_ascii_alphanumeric()
        && last.is_ascii_alphanumeric()
        && bytes
            .iter()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b'_'))
}

/// Resolve the license for a requirement entry that is not a PyPI package name
/// (such as a local path `./unidecode` or URL). Never queries PyPI.
fn resolve_non_pypi_python_license(project_dir: &Path, spec: &str, no_local: bool) -> String {
    if !no_local {
        if let Some(license) = detect_local_python_package_license(project_dir, spec) {
            log(
                LogLevel::Info,
                &format!("Found license in local path for {spec}: {license}"),
            );
            return license;
        }
    }
    String::from("Unknown")
}

/// Strip trailing `[extra,...]` from a local path requirement (e.g. `./pkg[dev]`),
/// leaving bracketed directory segments earlier in the path untouched.
fn strip_trailing_extras(spec: &str) -> &str {
    if let Some(without_close) = spec.strip_suffix(']') {
        if let Some(open) = without_close.rfind('[') {
            let after_last_sep = spec.rfind(['/', '\\']).map_or(0, |idx| idx + 1);
            if open >= after_last_sep && open > 0 {
                return spec[..open].trim_end();
            }
        }
    }
    spec
}

/// Resolve a non-PyPI requirement spec to a local directory when it points to one.
fn local_python_package_dir(project_dir: &Path, spec: &str) -> Option<PathBuf> {
    let raw = strip_trailing_extras(spec.trim());
    if raw.is_empty() {
        return None;
    }

    let candidate = if let Some(rest) = raw.strip_prefix("file://") {
        let path_str = rest.strip_prefix("localhost").unwrap_or(rest);
        if !path_str.starts_with('/') {
            return None;
        }
        #[cfg(windows)]
        let path_str = {
            let bytes = path_str.as_bytes();
            if bytes.len() >= 3
                && bytes[0] == b'/'
                && bytes[1].is_ascii_alphabetic()
                && bytes[2] == b':'
            {
                &path_str[1..]
            } else {
                path_str
            }
        };
        PathBuf::from(path_str)
    } else if raw.contains("://") {
        return None;
    } else {
        project_dir.join(raw)
    };

    candidate.is_dir().then_some(candidate)
}

/// Read the license declared in a local Python package directory:
/// first `pyproject.toml` (`[project].license`, `[project].classifiers`,
/// `[tool.poetry].license`), then license files / SPDX headers in the directory.
fn detect_local_python_package_license(project_dir: &Path, spec: &str) -> Option<String> {
    let dir = local_python_package_dir(project_dir, spec)?;
    license_from_local_pyproject(&dir).or_else(|| detect_license_in_dir(&dir))
}

fn license_from_local_pyproject(dir: &Path) -> Option<String> {
    let content = fs::read_to_string(dir.join("pyproject.toml")).ok()?;
    let toml: TomlValue = toml::from_str(&content).ok()?;

    if let Some(project) = toml.get("project").and_then(TomlValue::as_table) {
        if let Some(license_val) = project.get("license") {
            if let Some(license) = license_val
                .as_str()
                .map(str::trim)
                .filter(|v| !v.is_empty() && !v.eq_ignore_ascii_case("UNKNOWN"))
            {
                return Some(license.to_string());
            }
            if let Some(table) = license_val.as_table() {
                if let Some(text) = table
                    .get("text")
                    .and_then(TomlValue::as_str)
                    .map(str::trim)
                    .filter(|v| !v.is_empty() && !v.eq_ignore_ascii_case("UNKNOWN"))
                {
                    if !text.contains('\n') && text.len() <= 100 {
                        return Some(text.to_string());
                    }
                    if let Some(spdx) = detect_license_from_content(text) {
                        return Some(spdx);
                    }
                }
                if let Some(file) = table.get("file").and_then(TomlValue::as_str).map(str::trim) {
                    let rel = Path::new(file);
                    if !file.is_empty()
                        && !rel.is_absolute()
                        && !rel
                            .components()
                            .any(|c| matches!(c, std::path::Component::ParentDir))
                    {
                        if let Ok(text) = fs::read_to_string(dir.join(rel)) {
                            if let Some(spdx) = detect_license_from_content(&text) {
                                return Some(spdx);
                            }
                        }
                    }
                }
            }
        }

        if let Some(classifiers) = project.get("classifiers").and_then(TomlValue::as_array) {
            if let Some(title) = classifiers
                .iter()
                .filter_map(TomlValue::as_str)
                .filter(|c| c.starts_with("License ::"))
                .filter_map(|c| c.rsplit(" :: ").next())
                .find(|title| *title != "OSI Approved")
            {
                return Some(title.to_string());
            }
        }
    }

    toml.get("tool")
        .and_then(|t| t.get("poetry"))
        .and_then(|p| p.get("license"))
        .and_then(TomlValue::as_str)
        .map(str::trim)
        .filter(|v| !v.is_empty() && !v.eq_ignore_ascii_case("UNKNOWN"))
        .map(str::to_string)
}

/// Fetch the license for a Python dependency, trying local sources first, then PyPI
pub fn fetch_license_for_python_dependency(name: &str, version: &str, no_local: bool) -> String {
    if !is_valid_pypi_name(name) {
        return String::from("Unknown");
    }
    let site_packages = if no_local {
        Vec::new()
    } else {
        get_python_site_packages_paths()
    };
    fetch_license_for_python_package(&site_packages, name, version)
}

/// [`fetch_license_for_python_dependency`] against site-packages directories the caller already
/// listed.
fn fetch_license_for_python_package(
    site_packages: &[PathBuf],
    name: &str,
    version: &str,
) -> String {
    if !is_valid_pypi_name(name) {
        return String::from("Unknown");
    }

    if let Some(license) = get_license_from_local_site_packages(site_packages, name) {
        log(
            LogLevel::Info,
            &format!("Found license in local site-packages for {name}: {license}"),
        );
        return license;
    }

    fetch_license_from_pypi(name, version)
}

fn get_license_from_local_site_packages(
    site_packages: &[PathBuf],
    package_name: &str,
) -> Option<String> {
    if !is_valid_pypi_name(package_name) {
        return None;
    }
    for site_packages in site_packages {
        if let Some(license) = check_site_package_metadata(site_packages, package_name) {
            return Some(license);
        }

        if let Some(license) = check_site_package_license_file(site_packages, package_name) {
            return Some(license);
        }
    }
    None
}

pub(crate) fn get_python_site_packages_paths() -> Vec<std::path::PathBuf> {
    let mut paths = Vec::new();

    if let Ok(output) = crate::command::lookup(
        "python3 -c site",
        Command::new("python3").args([
            "-c",
            "import site; print('\\n'.join(site.getsitepackages()))",
        ]),
    ) {
        if output.status.success() {
            let stdout = String::from_utf8_lossy(&output.stdout);
            for line in stdout.lines() {
                paths.push(std::path::PathBuf::from(line.trim()));
            }
        }
    }

    if let Ok(output) = crate::command::lookup(
        "python -c site",
        Command::new("python").args([
            "-c",
            "import site; print('\\n'.join(site.getsitepackages()))",
        ]),
    ) {
        if output.status.success() {
            let stdout = String::from_utf8_lossy(&output.stdout);
            for line in stdout.lines() {
                let path = std::path::PathBuf::from(line.trim());
                if !paths.contains(&path) {
                    paths.push(path);
                }
            }
        }
    }

    paths
}

fn check_site_package_metadata(site_packages: &Path, package_name: &str) -> Option<String> {
    let metadata_file = site_packages
        .join(format!("{package_name}.dist-info"))
        .join("METADATA");

    if metadata_file.exists() {
        if let Ok(content) = fs::read_to_string(&metadata_file) {
            for line in content.lines() {
                if line.starts_with("License:") {
                    if let Some(license) = line.strip_prefix("License:") {
                        let license = license.trim();
                        if !license.is_empty() && license != "UNKNOWN" {
                            return Some(license.to_string());
                        }
                    }
                }
            }
        }
    }

    let normalized_name = package_name.replace('-', "_");
    let metadata_file_normalized = site_packages
        .join(format!("{normalized_name}.dist-info"))
        .join("METADATA");

    if metadata_file_normalized.exists() {
        if let Ok(content) = fs::read_to_string(&metadata_file_normalized) {
            for line in content.lines() {
                if line.starts_with("License:") {
                    if let Some(license) = line.strip_prefix("License:") {
                        let license = license.trim();
                        if !license.is_empty() && license != "UNKNOWN" {
                            return Some(license.to_string());
                        }
                    }
                }
            }
        }
    }

    None
}

fn check_site_package_license_file(site_packages: &Path, package_name: &str) -> Option<String> {
    [
        site_packages.join(package_name),
        site_packages.join(package_name.replace('-', "_")),
    ]
    .iter()
    .find_map(|package_dir| detect_license_in_dir(package_dir))
}

fn fetch_license_from_pypi(name: &str, version: &str) -> String {
    let Some(json) = fetch_pypi_json(name, version) else {
        return String::from("Unknown");
    };
    match license_from_pypi_info(&json["info"]) {
        Some(license) => {
            log(
                LogLevel::Info,
                &format!("License found for {name}: {license}"),
            );
            license
        }
        None => {
            log(
                LogLevel::Warn,
                &format!("No license found for {name} ({version})"),
            );
            format!("Unknown license for {name}: {version}")
        }
    }
}

/// PyPI answers per package, kept for the run. Resolving transitive dependencies and looking up
/// licenses read the same document, so each package is fetched once.
static PYPI_JSON: OnceLock<Mutex<HashMap<String, Option<Arc<Value>>>>> = OnceLock::new();

/// Fetch a package's PyPI JSON, for `version` when it names a release, else the latest one.
///
/// A transitive requirement carries a bound (`>=1.0`) or nothing, not a pin, so the bound is tried
/// as a version and a miss falls back to the latest release rather than leaving the package
/// unknown.
fn fetch_pypi_json(name: &str, version: &str) -> Option<Arc<Value>> {
    if !is_valid_pypi_name(name) {
        return None;
    }

    let key = format!("{name}@{version}");
    let cache = PYPI_JSON.get_or_init(Default::default);
    if let Some(cached) = cache.lock().ok().and_then(|c| c.get(&key).cloned()) {
        return cached;
    }

    let mut urls = Vec::new();
    if !version.is_empty() && version != "latest" {
        urls.push(format!("https://pypi.org/pypi/{name}/{version}/json"));
    }
    urls.push(format!("https://pypi.org/pypi/{name}/json"));

    let json = urls.iter().find_map(|url| {
        log(LogLevel::Info, &format!("Fetching from PyPI: {url}"));
        let response = crate::http_stats::get(url)
            .inspect_err(|err| log_error(&format!("Failed to fetch metadata for {name}"), err))
            .ok()?;
        let status = response.status();
        if !status.is_success() {
            log(
                LogLevel::Info,
                &format!("PyPI returned HTTP {status} for {url}"),
            );
            return None;
        }
        response
            .json::<Value>()
            .inspect_err(|err| log_error(&format!("Failed to parse JSON for {name}"), err))
            .ok()
            .map(Arc::new)
    });

    if let Ok(mut cache) = cache.lock() {
        cache.insert(key, json.clone());
    }
    json
}

/// A package's license from PyPI's `info`: the PEP 639 `license_expression`, then the free text
/// `license` field when it is a name rather than a pasted license text, then a trove classifier.
fn license_from_pypi_info(info: &Value) -> Option<String> {
    let field = |key: &str| {
        info[key]
            .as_str()
            .map(str::trim)
            .filter(|value| !value.is_empty() && !value.eq_ignore_ascii_case("UNKNOWN"))
    };
    if let Some(expression) = field("license_expression") {
        return Some(expression.to_string());
    }
    if let Some(license) = field("license").filter(|l| !l.contains('\n') && l.len() <= 100) {
        return Some(license.to_string());
    }
    info["classifiers"]
        .as_array()?
        .iter()
        .filter_map(Value::as_str)
        .filter(|c| c.starts_with("License ::"))
        .filter_map(|c| c.rsplit(" :: ").next())
        .find(|title| *title != "OSI Approved")
        .map(str::to_string)
}

/// Traverse local pip includes even when uv resolved the dependencies. A lockfile
/// can still resolve after an included file has been damaged.
fn read_requirements(root: &Path, compiled: bool) -> Vec<(String, String)> {
    let mut deps = Vec::new();
    let mut pending = vec![root.to_path_buf()];
    let mut seen = HashSet::new();
    while let Some(path) = pending.pop() {
        // Resolve aliases for cycle detection only. Includes are relative to the
        // path used to open this file, which may itself be a symlink.
        if !seen.insert(path.canonicalize().unwrap_or_else(|_| path.clone())) {
            continue;
        }

        let bytes = match fs::read(&path) {
            Ok(bytes) => bytes,
            // uv pip compile can expand variables and unescape include paths.
            // A literal lookup may therefore fail after a successful compile.
            Err(err) if compiled && err.kind() == std::io::ErrorKind::NotFound => continue,
            Err(err) => {
                crate::unreadable::record(&path, err);
                continue;
            }
        };
        let text = match String::from_utf8(bytes) {
            Ok(text) => text,
            Err(_) if compiled => continue,
            Err(err) => {
                crate::unreadable::record(&path, err.utf8_error());
                // Keep readable lines around non-UTF-8 comments, but don't
                // interpret UTF-16 bytes as package names.
                if err.as_bytes().contains(&0) {
                    continue;
                }
                String::from_utf8_lossy(err.as_bytes()).into_owned()
            }
        };
        if let Err(reason) = crate::unreadable::validate(&path, &text) {
            crate::unreadable::record(&path, reason);
            continue;
        }

        for line in logical_requirement_lines(text.trim_start_matches('\u{feff}')) {
            let line = line.trim();
            if let Some(include) = requirement_include(line) {
                if !include.contains("://") {
                    pending.push(path.with_file_name(include));
                } else if !compiled {
                    crate::unreadable::record(
                        &path,
                        "could not resolve remote requirements include",
                    );
                }
            } else if let Some(dep) = parse_requirement_line(line) {
                deps.push(dep);
            }
        }
    }
    deps
}

/// Join backslash-continued physical lines according to pip's requirements format,
/// without joining comment-only lines onto the next line.
fn logical_requirement_lines(text: &str) -> Vec<String> {
    let mut lines = Vec::new();
    let mut current = String::new();
    let mut continuing = false;

    for raw in text.lines() {
        let raw = raw.strip_suffix('\r').unwrap_or(raw);
        if continuing {
            if raw.trim_start().starts_with('#') {
                lines.push(std::mem::take(&mut current));
                continuing = false;
            } else if let Some(prefix) = raw.strip_suffix('\\') {
                current.push_str(prefix);
            } else {
                current.push_str(raw);
                lines.push(std::mem::take(&mut current));
                continuing = false;
            }
        } else if !raw.trim_start().starts_with('#') {
            if let Some(prefix) = raw.strip_suffix('\\') {
                current.push_str(prefix);
                continuing = true;
            } else {
                lines.push(raw.to_string());
            }
        } else {
            lines.push(raw.to_string());
        }
    }

    if continuing && !current.is_empty() {
        lines.push(current);
    }

    lines
}

/// Strip a pip requirements comment: `#` begins a comment only at the start of a line
/// or immediately after whitespace, keeping URL fragments like `#sha256=...`.
fn strip_requirement_comment(line: &str) -> &str {
    for (i, _) in line.match_indices('#') {
        if i == 0 || line[..i].ends_with(char::is_whitespace) {
            return line[..i].trim_end();
        }
    }
    line.trim_end()
}

/// Strip per-requirement pip options (such as `--hash=...`) outside quoted marker values.
fn strip_requirement_options(line: &str) -> &str {
    let mut in_quote: Option<char> = None;
    let mut prev_whitespace = false;
    for (i, ch) in line.char_indices() {
        match in_quote {
            Some(q) if ch == q => in_quote = None,
            Some(_) => {}
            None if ch == '\'' || ch == '"' => in_quote = Some(ch),
            None if ch == '-' && prev_whitespace => return line[..i].trim_end(),
            None => {}
        }
        prev_whitespace = ch.is_whitespace();
    }
    line.trim_end()
}

fn requirement_include(line: &str) -> Option<&str> {
    let value = line.strip_prefix("-r").or_else(|| {
        let rest = line.strip_prefix("--requirement")?;
        rest.strip_prefix('=')
            .or_else(|| rest.strip_prefix(char::is_whitespace))
    })?;
    let value = strip_requirement_comment(value);
    let path = value.trim().trim_matches(['\'', '"']);
    (!path.is_empty()).then_some(path)
}

/// Version reported for the specifier part of a requirement. An exact pin wins,
/// then the lower bound, then any other bound. A range therefore reports the
/// same version in either order (`>=1.0,<2` and `<2,>=1.0` both give `1.0`).
/// Specifiers that name no version (`!=1.0`, a direct URL) give `latest`.
fn requirement_version(spec: &str) -> String {
    let mut bounds: Vec<(&str, String)> = Vec::new();
    for clause in spec.split(',') {
        let clause = clause.trim().trim_matches(['(', ')']).trim();
        for op in ["===", "==", ">=", "<=", "!=", "~=", ">", "<"] {
            if let Some(version) = clause.strip_prefix(op) {
                let version = version
                    .trim()
                    .trim_matches('"')
                    .trim_matches('\'')
                    .replace(['^', '~'], "");
                if !version.is_empty() {
                    bounds.push((op, version));
                }
                break;
            }
        }
    }

    for op in ["===", "==", ">=", ">", "~=", "<=", "<"] {
        if let Some((_, version)) = bounds.iter().find(|(found, _)| *found == op) {
            return version.clone();
        }
    }

    "latest".to_string()
}

/// Parse a requirement line from requirements.txt supporting various formats
/// Handles requirements.txt format with optional environment markers, inline comments,
/// extras, hashes/per-requirement options, and trailing line continuations.
/// Examples:
/// - "requests==2.31.0"
/// - "flask>=2.0.0"
/// - "django; python_version >= '3.8'"
/// - "numpy>=1.20.0; sys_platform == 'linux'"
fn parse_requirement_line(line: &str) -> Option<(String, String)> {
    let line = strip_requirement_comment(line.trim());
    let line = line.strip_suffix('\\').unwrap_or(line).trim();

    if line.is_empty() || line.starts_with('-') {
        return None;
    }

    let line = strip_requirement_options(line);
    if line.is_empty() {
        return None;
    }

    // Extract marker if present
    let (base_req, marker) = if let Some((base, marker_str)) = line.split_once(';') {
        (base.trim(), EnvironmentMarker::parse(marker_str))
    } else {
        (line, None)
    };

    // Log marker information if present
    if let Some(marker) = &marker {
        log_debug(
            "Environment Marker (requirements.txt)",
            &format!("Detected marker: {} -> {}", marker.raw, marker.describe()),
        );
    }

    // A package name can only hold letters, digits, `.`, `-` and `_`, so read
    // it first; everything after it is the version specifier.
    let name_end = base_req
        .find(|c: char| !(c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_')))
        .unwrap_or(base_req.len());
    let name = &base_req[..name_end];
    let mut rest = base_req[name_end..].trim_start();
    // Skip extras such as the `[security]` in `requests[security]>=2.0`.
    if rest.starts_with('[') {
        if let Some(end) = rest.find(']') {
            rest = rest[end + 1..].trim_start();
        }
    }

    // A URL or a path (`git+https://...`, `../pkg`, `/opt/pkg.whl`) isn't a name
    // with a specifier. Keep it whole so its license lookup still reports Unknown.
    if !rest.is_empty() && !rest.starts_with(['=', '<', '>', '!', '~', '@', '(', '#']) {
        return Some((base_req.to_string(), "latest".to_string()));
    }

    if name.is_empty() {
        return None;
    }

    // `name @ ./pkg` installs that folder, not the PyPI package called `name`.
    // conda's `pip freeze` writes `name @ file:///...` with a folder of the build
    // machine, so a `file://` folder only counts when it exists.
    if let Some(target) = rest.strip_prefix('@').map(str::trim) {
        if !target.contains("://") || local_python_package_dir(Path::new(""), target).is_some() {
            return Some((target.to_string(), "latest".to_string()));
        }
    }

    Some((name.to_string(), requirement_version(rest)))
}

/// Resolve all Python dependencies (direct + transitive) with configurable depth
fn resolve_python_dependencies(
    project_deps: Option<Vec<(String, String)>>,
    package_file_path: &str,
    max_depth: u32,
) -> Vec<(String, String)> {
    log(
        LogLevel::Info,
        &format!("Resolving Python dependencies (including transitive up to depth {max_depth})"),
    );

    let (uv_deps, compiled) = resolve_with_uv(package_file_path, max_depth).unwrap_or_default();
    let path = Path::new(package_file_path);
    let direct_deps = project_deps.unwrap_or_else(|| read_requirements(path, compiled));
    if !uv_deps.is_empty() || (compiled && path.ends_with("requirements.txt")) {
        log(
            LogLevel::Info,
            &format!(
                "Resolved {} dependencies using uv (depth {})",
                uv_deps.len(),
                max_depth
            ),
        );
        return uv_deps;
    }

    // Fallback to PyPI-based transitive resolution
    log(
        LogLevel::Info,
        "Falling back to PyPI-based transitive dependency resolution",
    );
    resolve_with_pypi(&direct_deps, max_depth)
}

/// Resolve with uv, indicating whether it compiled the input file or used `uv.lock`.
fn resolve_with_uv(
    package_file_path: &str,
    max_depth: u32,
) -> Result<(Vec<(String, String)>, bool), String> {
    let project_dir = Path::new(package_file_path)
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));

    log(
        LogLevel::Info,
        &format!("Attempting to resolve dependencies with uv (max depth: {max_depth})"),
    );

    // Try uv lock command first (for uv-managed projects)
    if let Ok(output) = crate::command::list(
        "uv lock",
        Command::new("uv")
            .args(["lock", "--dry-run"])
            .current_dir(project_dir),
    ) {
        if output.status.success() {
            // Parse uv.lock file if it exists
            let lock_file = project_dir.join("uv.lock");
            if lock_file.exists() {
                if let Ok(deps) = parse_uv_lock(&lock_file, max_depth) {
                    log(
                        LogLevel::Info,
                        &format!("Resolved {} dependencies from uv.lock", deps.len()),
                    );
                    return Ok((deps, false));
                }
            }
        }
    }

    // Try pip-compile style resolution using uv. It runs from the project directory, so it gets the
    // file's name rather than a path that may be relative to somewhere else.
    let file_name = Path::new(package_file_path)
        .file_name()
        .ok_or("Cannot determine dependency file name")?;
    if let Ok(output) = crate::command::list(
        "uv pip compile",
        Command::new("uv")
            .args([
                "pip".as_ref(),
                "compile".as_ref(),
                "--quiet".as_ref(),
                file_name,
            ])
            .current_dir(project_dir),
    ) {
        if output.status.success() {
            let stdout_str = String::from_utf8_lossy(&output.stdout);
            let deps = parse_pip_compile_output(&stdout_str);
            log(
                LogLevel::Info,
                &format!(
                    "Resolved {} dependencies from pip-compile output",
                    deps.len()
                ),
            );
            return Ok((deps, true));
        }
    }

    Err("uv resolution failed".to_string())
}

/// Parse uv.lock file to extract dependencies with depth awareness
fn parse_uv_lock(lock_file: &Path, max_depth: u32) -> Result<Vec<(String, String)>, String> {
    let content =
        fs::read_to_string(lock_file).map_err(|e| format!("Failed to read uv.lock: {e}"))?;

    // uv.lock is TOML format
    let lock_data: TomlValue =
        toml::from_str(&content).map_err(|e| format!("Failed to parse uv.lock: {e}"))?;

    let mut deps = Vec::new();

    log(
        LogLevel::Info,
        &format!("Parsing uv.lock with max depth {max_depth}"),
    );

    // Extract packages from uv.lock format
    if let Some(packages) = lock_data.get("package").and_then(|p| p.as_array()) {
        for package in packages {
            if let Some(package_table) = package.as_table() {
                if let (Some(name), Some(version)) = (
                    package_table.get("name").and_then(|n| n.as_str()),
                    package_table.get("version").and_then(|v| v.as_str()),
                ) {
                    deps.push((name.to_string(), version.to_string()));
                }
            }
        }

        log(
            LogLevel::Info,
            &format!(
                "Extracted {} dependencies from uv.lock (all depths included)",
                deps.len()
            ),
        );
    }

    Ok(deps)
}

/// Parse pip-compile style output to extract dependencies
fn parse_pip_compile_output(output: &str) -> Vec<(String, String)> {
    let mut deps = Vec::new();

    for line in logical_requirement_lines(output) {
        if let Some((name, version)) = parse_requirement_line(&line) {
            deps.push((name, version));
        }
    }

    deps
}

/// Resolve transitive dependencies using PyPI API with configurable depth limit
fn resolve_with_pypi(direct_deps: &[(String, String)], max_depth: u32) -> Vec<(String, String)> {
    resolve_with_pypi_using(direct_deps, max_depth, fetch_pypi_dependencies)
}

/// [`resolve_with_pypi`] with the registry replaced by `fetch_dependencies`, so a test needs no
/// network.
///
/// The queue is FIFO, so a package is visited at its shortest distance from a direct dependency and
/// the requirements file's line order stops mattering: the pinned version a project declares is
/// recorded before the constraint a dependency states, and the first version found for a name is
/// the one kept ([#385](https://github.com/anistark/feluda/issues/385)).
fn resolve_with_pypi_using(
    direct_deps: &[(String, String)],
    max_depth: u32,
    fetch_dependencies: impl Fn(&str, &str) -> Result<Vec<(String, String)>, String>,
) -> Vec<(String, String)> {
    let mut all_deps: HashMap<String, String> = HashMap::new();
    let mut processed = HashSet::new();
    let mut to_process: VecDeque<(String, String, u32)> = direct_deps
        .iter()
        .map(|(name, version)| (name.clone(), version.clone(), 0))
        .collect();

    log(
        LogLevel::Info,
        &format!(
            "Starting PyPI-based resolution with {} direct dependencies (max depth: {})",
            direct_deps.len(),
            max_depth
        ),
    );

    let mut depth_stats = HashMap::new();

    // Iteratively resolve dependencies with depth tracking
    while let Some((name, version, depth)) = to_process.pop_front() {
        let key = format!("{name}@{version}");
        if processed.contains(&key) {
            continue;
        }

        // Skip if we've exceeded max depth
        if depth >= max_depth {
            log(
                LogLevel::Info,
                &format!("Skipping {name}@{version} - exceeded max depth {max_depth}"),
            );
            continue;
        }

        processed.insert(key);
        // The nearest requirement wins: a pinned `urllib3==1.26.20` in the project stays, even
        // when a dependency's `urllib3>=1.21.1` arrives later.
        all_deps
            .entry(name.clone())
            .or_insert_with(|| version.clone());

        // Track depth statistics
        *depth_stats.entry(depth).or_insert(0) += 1;

        log(
            LogLevel::Info,
            &format!("Resolving dependencies for: {name}@{version} (depth {depth})"),
        );

        // Fetch dependencies for this package
        if let Ok(transitive_deps) = fetch_dependencies(&name, &version) {
            log(
                LogLevel::Info,
                &format!(
                    "Found {} transitive dependencies for {} at depth {}",
                    transitive_deps.len(),
                    name,
                    depth
                ),
            );

            for (dep_name, dep_version) in transitive_deps {
                let dep_key = format!("{dep_name}@{dep_version}");
                if !processed.contains(&dep_key) {
                    to_process.push_back((dep_name, dep_version, depth + 1));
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
            "PyPI resolution completed. Total dependencies: {} (explored up to depth {})",
            all_deps.len(),
            max_depth
        ),
    );

    // `all_deps` is a HashMap; sorted, two runs over the same requirements report the same order.
    let mut all_deps: Vec<(String, String)> = all_deps.into_iter().collect();
    all_deps.sort();
    all_deps
}

/// Fetch dependencies from PyPI for a specific package
fn fetch_pypi_dependencies(name: &str, version: &str) -> Result<Vec<(String, String)>, String> {
    let Some(json) = fetch_pypi_json(name, version) else {
        return Ok(Vec::new());
    };
    let deps = json["info"]["requires_dist"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .filter(|req| !needs_extra(req))
        .filter_map(parse_pypi_requirement)
        .collect();
    Ok(deps)
}

/// Whether a `requires_dist` entry only applies when an extra is asked for (`; extra == "dev"`).
/// Nothing feluda reads asks for extras of a transitive dependency, so those are not installed.
fn needs_extra(req: &str) -> bool {
    req.split_once(';').is_some_and(|(_, marker)| {
        marker
            .split(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))
            .any(|token| token == "extra")
    })
}

/// Parse a PyPI requires_dist requirement string with full PEP 508 support
/// Handles requirements like:
/// - "requests>=2.20.0"
/// - "flask"
/// - "typing-extensions>=3.7.4; python_version < '3.8'"
/// - "urllib3 (<3,>=1.21.1); python_version >= '3.10'"
/// - "package[extra1,extra2]; sys_platform == 'win32'"
fn parse_pypi_requirement(req_str: &str) -> Option<(String, String)> {
    let req_str = req_str.trim();

    // Parse the requirement and extract marker separately
    let (base_req, marker) = if let Some((base, marker_str)) = req_str.split_once(';') {
        (base.trim(), EnvironmentMarker::parse(marker_str))
    } else {
        (req_str, None)
    };

    // Log marker information if present
    if let Some(marker) = &marker {
        log_debug(
            "Environment Marker",
            &format!("Detected marker: {} -> {}", marker.raw, marker.describe()),
        );
    }

    // Parse base requirement (name and version)
    let mut chars = base_req.chars().peekable();
    let mut name = String::new();

    // Extract package name (stop at version constraints, spaces, or extras)
    while let Some(ch) = chars.peek() {
        if ">=<!~=()[".contains(*ch) || ch.is_whitespace() {
            break;
        }
        if let Some(ch) = chars.next() {
            name.push(ch);
        }
    }

    let name = name.trim().to_string();
    if name.is_empty() {
        return None;
    }

    // Skip extras in square brackets if present (e.g., package[extra1,extra2])
    while let Some(ch) = chars.peek() {
        if *ch == '[' {
            chars.next(); // consume '['
            for ch in chars.by_ref() {
                if ch == ']' {
                    break;
                }
            }
        } else {
            break;
        }
    }

    // Skip whitespace and parentheses
    while let Some(ch) = chars.peek() {
        if ch.is_whitespace() || *ch == '(' {
            chars.next();
        } else {
            break;
        }
    }

    // Extract version constraint
    let remaining: String = chars.collect();
    let remaining = remaining.trim_end_matches(')').trim();

    if remaining.is_empty() {
        return Some((name, "latest".to_string()));
    }

    // Parse version constraints
    let constraints: Vec<&str> = remaining.split(',').collect();
    let mut best_version = "latest";

    for constraint in &constraints {
        if let Some((_operator, version_part)) = parse_version_constraint(constraint.trim()) {
            if constraint.trim().starts_with(">=") || constraint.trim().starts_with("==") {
                best_version = version_part.trim();
                break;
            } else if best_version == "latest" {
                best_version = version_part.trim();
            }
        }
    }

    Some((name, best_version.to_string()))
}

/// Parse version constraint operators
fn parse_version_constraint(constraint: &str) -> Option<(&str, &str)> {
    let constraint = constraint.trim();

    if let Some(version) = constraint.strip_prefix(">=") {
        Some((">=", version.trim()))
    } else if let Some(version) = constraint.strip_prefix("<=") {
        Some(("<=", version.trim()))
    } else if let Some(version) = constraint.strip_prefix("==") {
        Some(("==", version.trim()))
    } else if let Some(version) = constraint.strip_prefix("~=") {
        Some(("~=", version.trim()))
    } else if let Some(version) = constraint.strip_prefix("!=") {
        Some(("!=", version.trim()))
    } else if let Some(version) = constraint.strip_prefix(">") {
        Some((">", version.trim()))
    } else {
        constraint
            .strip_prefix("<")
            .map(|version| ("<", version.trim()))
    }
}

/// Extract direct deps from a parsed pyproject.toml's `[project] dependencies` array.
/// Returns (name, version) pairs; version is "latest" when no constraint is present.
fn extract_pep508_deps_from_toml(toml_config: &TomlValue) -> Vec<(String, String)> {
    let mut deps = Vec::new();
    if let Some(arr) = toml_config
        .as_table()
        .and_then(|t| t.get("project"))
        .and_then(|p| p.as_table())
        .and_then(|t| t.get("dependencies"))
        .and_then(|d| d.as_array())
    {
        for dep in arr {
            if let Some(dep_str) = dep.as_str() {
                deps.push(split_pep508_dep(dep_str));
            }
        }
    }
    deps
}

fn split_pep508_dep(dep_str: &str) -> (String, String) {
    if let Some((n, v)) = dep_str
        .split_once("==")
        .or_else(|| dep_str.split_once(">="))
        .or_else(|| dep_str.split_once(">"))
        .or_else(|| dep_str.split_once("~="))
        .or_else(|| dep_str.split_once("<="))
        .or_else(|| dep_str.split_once("<"))
    {
        (n.trim().to_string(), v.trim().to_string())
    } else {
        (dep_str.trim().to_string(), "latest".to_string())
    }
}

fn is_uv_workspace_root(toml_config: &TomlValue) -> bool {
    toml_config
        .as_table()
        .and_then(|t| t.get("tool"))
        .and_then(|t| t.as_table())
        .and_then(|t| t.get("uv"))
        .and_then(|u| u.as_table())
        .and_then(|u| u.get("workspace"))
        .is_some()
}

/// Expand a `[tool.uv.workspace]` block into a list of member directories.
///
/// Honors the `members` glob list and the optional `exclude` patterns. The exclude
/// match is intentionally simple — it strips a trailing `/*` and compares the prefix.
fn collect_uv_workspace_member_dirs(project_root: &Path, toml_config: &TomlValue) -> Vec<PathBuf> {
    let workspace = match toml_config
        .as_table()
        .and_then(|t| t.get("tool"))
        .and_then(|t| t.get("uv"))
        .and_then(|u| u.get("workspace"))
        .and_then(|w| w.as_table())
    {
        Some(w) => w,
        None => return Vec::new(),
    };

    let members: Vec<&str> = workspace
        .get("members")
        .and_then(|m| m.as_array())
        .map(|arr| arr.iter().filter_map(|v| v.as_str()).collect())
        .unwrap_or_default();

    let exclude: Vec<&str> = workspace
        .get("exclude")
        .and_then(|m| m.as_array())
        .map(|arr| arr.iter().filter_map(|v| v.as_str()).collect())
        .unwrap_or_default();

    let mut result = Vec::new();
    for pattern in members {
        for dir in expand_uv_member_pattern(project_root, pattern) {
            if !is_uv_member_excluded(&dir, project_root, &exclude) {
                result.push(dir);
            }
        }
    }
    result
}

fn expand_uv_member_pattern(project_root: &Path, pattern: &str) -> Vec<PathBuf> {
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

fn is_uv_member_excluded(dir: &Path, project_root: &Path, exclude: &[&str]) -> bool {
    let rel = match dir.strip_prefix(project_root) {
        Ok(r) => r.to_string_lossy().replace('\\', "/"),
        Err(_) => return false,
    };
    for pat in exclude {
        let prefix = pat.strip_suffix("/*").unwrap_or(pat);
        if rel == prefix || rel.starts_with(&format!("{prefix}/")) {
            return true;
        }
    }
    false
}

/// Build a map from dep name -> set of workspace member names that declare it.
///
/// Returns an empty map for non-workspace pyproject.toml files. The root project's
/// own deps are attributed to its `[project] name` (or "root" if unnamed).
fn build_uv_workspace_attribution(
    project_root: &Path,
    pyproject_path: &str,
) -> HashMap<String, BTreeSet<String>> {
    let mut attribution: HashMap<String, BTreeSet<String>> = HashMap::new();

    let root_content = match fs::read_to_string(pyproject_path) {
        Ok(c) => c,
        Err(_) => return attribution,
    };
    let root_toml: TomlValue = match toml::from_str(&root_content) {
        Ok(v) => v,
        Err(_) => return attribution,
    };

    if !is_uv_workspace_root(&root_toml) {
        return attribution;
    }

    let root_name = root_toml
        .as_table()
        .and_then(|t| t.get("project"))
        .and_then(|p| p.as_table())
        .and_then(|p| p.get("name"))
        .and_then(|n| n.as_str())
        .map(String::from)
        .unwrap_or_else(|| "root".to_string());
    record_uv_direct_deps(&root_toml, &root_name, &mut attribution);

    for member_dir in collect_uv_workspace_member_dirs(project_root, &root_toml) {
        let member_pyproject = member_dir.join("pyproject.toml");
        if !member_pyproject.exists() {
            continue;
        }
        let content = match fs::read_to_string(&member_pyproject) {
            Ok(c) => c,
            Err(_) => continue,
        };
        let member_toml: TomlValue = match toml::from_str(&content) {
            Ok(v) => v,
            Err(_) => continue,
        };
        let member_name = member_toml
            .as_table()
            .and_then(|t| t.get("project"))
            .and_then(|p| p.as_table())
            .and_then(|p| p.get("name"))
            .and_then(|n| n.as_str())
            .map(String::from)
            .unwrap_or_else(|| {
                member_dir
                    .file_name()
                    .and_then(|n| n.to_str())
                    .unwrap_or("unknown")
                    .to_string()
            });
        record_uv_direct_deps(&member_toml, &member_name, &mut attribution);
    }

    attribution
}

fn record_uv_direct_deps(
    toml_config: &TomlValue,
    member_name: &str,
    attribution: &mut HashMap<String, BTreeSet<String>>,
) {
    for (dep_name, _) in extract_pep508_deps_from_toml(toml_config) {
        attribution
            .entry(dep_name)
            .or_default()
            .insert(member_name.to_string());
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    #[test]
    fn test_analyze_python_licenses_pyproject_toml() {
        let temp_dir = TempDir::new().unwrap();
        let pyproject_toml_path = temp_dir.path().join("pyproject.toml");

        std::fs::write(
            &pyproject_toml_path,
            r#"[project]
    name = "test-project"
    version = "0.1.0"
    dependencies = [
        "requests>=2.31.0",
        "flask~=2.0.0"
    ]
    "#,
        )
        .unwrap();

        let config = FeludaConfig::default();
        let result = analyze_python_licenses(pyproject_toml_path.to_str().unwrap(), &config, false);
        assert!(!result.is_empty());
        assert!(result.iter().any(|info| info.name == "requests"));
        assert!(result.iter().any(|info| info.name == "flask"));
    }

    #[test]
    fn test_analyze_python_licenses_empty_file() {
        let temp_dir = TempDir::new().unwrap();
        let requirements_path = temp_dir.path().join("requirements.txt");

        std::fs::write(&requirements_path, "").unwrap();

        let config = FeludaConfig::default();
        let result = analyze_python_licenses(requirements_path.to_str().unwrap(), &config, false);
        assert!(result.is_empty());
    }

    #[test]
    fn test_analyze_python_licenses_invalid_format() {
        let temp_dir = TempDir::new().unwrap();
        let requirements_path = temp_dir.path().join("requirements.txt");

        std::fs::write(&requirements_path, "# This is a comment\n\n").unwrap();

        let config = FeludaConfig::default();
        let result = analyze_python_licenses(requirements_path.to_str().unwrap(), &config, false);
        assert!(result.is_empty());
    }

    #[test]
    fn test_analyze_python_licenses_packages_without_versions() {
        let temp_dir = TempDir::new().unwrap();
        let requirements_path = temp_dir.path().join("requirements.txt");

        std::fs::write(
            &requirements_path,
            "requests\nflask\n# This is a comment\nnumpy",
        )
        .unwrap();

        let config = FeludaConfig::default();
        let result = analyze_python_licenses(requirements_path.to_str().unwrap(), &config, false);
        // Process packages without explicit versions using transitive resolution
        assert!(!result.is_empty());
        assert!(result.iter().any(|info| info.name == "requests"));
        assert!(result.iter().any(|info| info.name == "flask"));
        assert!(result.iter().any(|info| info.name == "numpy"));
    }

    #[test]
    fn test_fetch_license_for_python_dependency_error_handling() {
        // Test with a definitely non-existent package
        let result = fetch_license_for_python_dependency(
            "definitely_nonexistent_package_12345",
            "1.0.0",
            false,
        );
        assert!(result.contains("Unknown") || result.contains("nonexistent"));
    }

    #[test]
    fn test_parse_requirement_line() {
        // Test various requirement formats
        assert_eq!(
            parse_requirement_line("requests==2.31.0"),
            Some(("requests".to_string(), "2.31.0".to_string()))
        );
        assert_eq!(
            parse_requirement_line("flask>=2.0.0"),
            Some(("flask".to_string(), "2.0.0".to_string()))
        );
        assert_eq!(
            parse_requirement_line("django"),
            Some(("django".to_string(), "latest".to_string()))
        );
    }

    #[test]
    fn test_parse_requirement_line_strips_comments_extras_hashes_and_continuations() {
        assert_eq!(
            parse_requirement_line("unidecode  # why"),
            Some(("unidecode".to_string(), "latest".to_string()))
        );
        assert_eq!(
            parse_requirement_line("pyqt5[x]==5.15.10"),
            Some(("pyqt5".to_string(), "5.15.10".to_string()))
        );
        assert_eq!(
            parse_requirement_line("requests[security, socks]"),
            Some(("requests".to_string(), "latest".to_string()))
        );
        assert_eq!(
            parse_requirement_line("six==1.16.0  # why"),
            Some(("six".to_string(), "1.16.0".to_string()))
        );
        assert_eq!(
            parse_requirement_line("six==1.16.0  # not 1.15; see =="),
            Some(("six".to_string(), "1.16.0".to_string()))
        );
        assert_eq!(
            parse_requirement_line("six==1.16.0 --hash=sha256:8abb2f1d86890a2d"),
            Some(("six".to_string(), "1.16.0".to_string()))
        );
        assert_eq!(
            parse_requirement_line("six==1.16.0 \\"),
            Some(("six".to_string(), "1.16.0".to_string()))
        );
        // `#` without leading whitespace is part of a URL fragment, not a comment.
        assert_eq!(
            parse_requirement_line("pkg @ https://example.com/a.whl#sha256=deadbeef"),
            Some(("pkg".to_string(), "latest".to_string()))
        );
        assert_eq!(
            parse_requirement_line("pkg @ https://example.com/a.whl#sha256=deadbeef  # pinned"),
            Some(("pkg".to_string(), "latest".to_string()))
        );
    }

    #[test]
    fn test_parse_requirement_line_keeps_specifiers_out_of_the_name() {
        let cases = [
            ("unidecode!=1.0", "unidecode", "latest"),
            ("unidecode<=1.3.8,>=1.0", "unidecode", "1.0"),
            ("unidecode<2,>=1.0", "unidecode", "1.0"),
            ("unidecode>=1.0,==1.3.*", "unidecode", "1.3.*"),
            ("unidecode (>=1.0)", "unidecode", "1.0"),
            (
                "unidecode @ https://files.pythonhosted.org/packages/Unidecode-1.3.8-py3-none-any.whl",
                "unidecode",
                "latest",
            ),
            ("unidecode>=1.0,<2", "unidecode", "1.0"),
            ("unidecode>=1.0,!=1.1", "unidecode", "1.0"),
            ("unidecode===1.3.8", "unidecode", "1.3.8"),
            ("onnxscript!=0.3.2", "onnxscript", "latest"),
            ("requests[security]>=2.0", "requests", "2.0"),
            (
                "unidecode!=1.0; python_version >= '3.8'",
                "unidecode",
                "latest",
            ),
            (
                "unidecode>=1.0; python_version >= '3.8'",
                "unidecode",
                "1.0",
            ),
            // A URL or a path is not a name with a specifier.
            (
                "git+https://github.com/psf/requests.git@main",
                "git+https://github.com/psf/requests.git@main",
                "latest",
            ),
            ("../mypkg", "../mypkg", "latest"),
            ("file:///opt/mypkg", "file:///opt/mypkg", "latest"),
            (
                "/opt/dist/mypkg-1.0-py3-none-any.whl",
                "/opt/dist/mypkg-1.0-py3-none-any.whl",
                "latest",
            ),
            ("${INSTALL_ROOT}/mypkg-1.0-py3-none-any.whl", "${INSTALL_ROOT}/mypkg-1.0-py3-none-any.whl", "latest"),
        ];
        for (line, name, version) in cases {
            assert_eq!(
                parse_requirement_line(line),
                Some((name.to_string(), version.to_string())),
                "{line}"
            );
        }
        // A bare specifier has no name and is still skipped.
        assert_eq!(parse_requirement_line("==1.0"), None);
    }

    #[test]
    fn test_parse_pip_compile_output_with_line_annotations_and_hashes() {
        let uv_output = "\
# This file was autogenerated by uv via the following command:
#    uv pip compile requirements.in --generate-hashes --annotation-style=line
unidecode==1.3.8 \\
    --hash=sha256:aaaa \\
    --hash=sha256:bbbb  # via -r requirements.in
six==1.16.0  # via -r requirements.in; see ==
pyqt5[x]==5.15.10 --hash=sha256:cccc
";
        assert_eq!(
            parse_pip_compile_output(uv_output),
            vec![
                ("unidecode".to_string(), "1.3.8".to_string()),
                ("six".to_string(), "1.16.0".to_string()),
                ("pyqt5".to_string(), "5.15.10".to_string()),
            ]
        );
    }

    #[test]
    fn test_read_requirements_handles_multiline_hashes_and_comments() {
        let temp_dir = TempDir::new().unwrap();
        let req_path = temp_dir.path().join("requirements.txt");
        std::fs::write(
            &req_path,
            "\
unidecode  # why
pyqt5[x]==5.15.10
six==1.16.0 \\
    --hash=sha256:8abb2f1d86890a2d \\
    --hash=sha256:1e61c37477a16264
",
        )
        .unwrap();

        assert_eq!(
            read_requirements(&req_path, false),
            vec![
                ("unidecode".to_string(), "latest".to_string()),
                ("pyqt5".to_string(), "5.15.10".to_string()),
                ("six".to_string(), "1.16.0".to_string()),
            ]
        );
    }

    #[test]
    fn test_read_requirements_comment_ending_in_backslash_ends_continuation() {
        let temp_dir = TempDir::new().unwrap();
        let req_path = temp_dir.path().join("requirements.txt");
        std::fs::write(&req_path, "six==1.16.0 \\\n    # via foo \\\nunidecode\n").unwrap();

        assert_eq!(
            read_requirements(&req_path, false),
            vec![
                ("six".to_string(), "1.16.0".to_string()),
                ("unidecode".to_string(), "latest".to_string()),
            ]
        );
    }

    #[test]
    fn test_parse_pypi_requirement() {
        // Test PyPI requires_dist format parsing
        assert_eq!(
            parse_pypi_requirement("requests>=2.20.0"),
            Some(("requests".to_string(), "2.20.0".to_string()))
        );
        assert_eq!(
            parse_pypi_requirement("typing-extensions>=3.7.4; python_version < '3.8'"),
            Some(("typing-extensions".to_string(), "3.7.4".to_string()))
        );
        assert_eq!(
            parse_pypi_requirement("flask"),
            Some(("flask".to_string(), "latest".to_string()))
        );

        // Test complex version constraints
        assert_eq!(
            parse_pypi_requirement("urllib3 (<3,>=1.21.1)"),
            Some(("urllib3".to_string(), "1.21.1".to_string()))
        );
        assert_eq!(
            parse_pypi_requirement("chardet (<6,>=3.0.2)"),
            Some(("chardet".to_string(), "3.0.2".to_string()))
        );
        assert_eq!(
            parse_pypi_requirement("PySocks (!=1.5.7,>=1.5.6)"),
            Some(("PySocks".to_string(), "1.5.6".to_string()))
        );
    }

    #[test]
    fn test_parse_environment_markers() {
        // Test simple markers
        let marker1 = EnvironmentMarker::parse("python_version < '3.8'");
        assert!(marker1.is_some());
        if let Some(m) = marker1 {
            assert!(!m.components.is_empty());
            assert!(m.components[0].variable.contains("python_version"));
            assert_eq!(m.components[0].operator, "<");
            assert_eq!(m.components[0].value, "3.8");
        }

        // Test marker with ==
        let marker2 = EnvironmentMarker::parse("sys_platform == 'win32'");
        assert!(marker2.is_some());
        if let Some(m) = marker2 {
            assert!(!m.components.is_empty());
            assert_eq!(m.components[0].operator, "==");
            assert_eq!(m.components[0].value, "win32");
        }

        // Test multiple conditions
        let marker3 = EnvironmentMarker::parse("python_version >= '3.6' and os_name == 'nt'");
        assert!(marker3.is_some());
        if let Some(m) = marker3 {
            assert_eq!(m.components.len(), 2);
        }

        // Test empty marker
        let marker4 = EnvironmentMarker::parse("");
        assert!(marker4.is_none());
    }

    #[test]
    fn test_parse_requirement_with_markers() {
        // Test requirements.txt format with markers
        assert_eq!(
            parse_requirement_line("requests==2.31.0"),
            Some(("requests".to_string(), "2.31.0".to_string()))
        );

        assert_eq!(
            parse_requirement_line("django>=3.2; python_version >= '3.8'"),
            Some(("django".to_string(), "3.2".to_string()))
        );

        assert_eq!(
            parse_requirement_line("numpy; sys_platform == 'linux'"),
            Some(("numpy".to_string(), "latest".to_string()))
        );

        // Test with multiple version constraints and markers
        // The lower bound is the version, in either order (#347)
        assert_eq!(
            parse_requirement_line("scipy>=1.7,<2.0; python_version >= '3.9'"),
            Some(("scipy".to_string(), "1.7".to_string()))
        );
    }

    #[test]
    fn test_parse_pypi_requirement_with_extras() {
        // Test requirements with extras (square brackets)
        assert_eq!(
            parse_pypi_requirement("requests[security]>=2.20.0"),
            Some(("requests".to_string(), "2.20.0".to_string()))
        );

        assert_eq!(
            parse_pypi_requirement("package[extra1,extra2]>=1.0; python_version >= '3.7'"),
            Some(("package".to_string(), "1.0".to_string()))
        );
    }

    #[test]
    fn test_marker_description() {
        let marker = EnvironmentMarker::parse("python_version < '3.8' and sys_platform == 'win32'");
        assert!(marker.is_some());
        if let Some(m) = marker {
            let description = m.describe();
            assert!(description.contains("python_version"));
            assert!(description.contains("sys_platform"));
        }
    }

    #[test]
    fn test_marker_applies_to_environment() {
        // All markers should return true (conservative approach)
        let marker1 = EnvironmentMarker::parse("python_version < '3.8'");
        assert!(marker1.unwrap().applies_to_environment());

        let marker2 = EnvironmentMarker::parse("sys_platform == 'darwin'");
        assert!(marker2.unwrap().applies_to_environment());
    }

    #[test]
    fn test_split_pep508_dep_variants() {
        assert_eq!(
            split_pep508_dep("fastapi==0.115.0"),
            ("fastapi".to_string(), "0.115.0".to_string())
        );
        assert_eq!(
            split_pep508_dep("click>=8.0"),
            ("click".to_string(), "8.0".to_string())
        );
        assert_eq!(
            split_pep508_dep("requests~=2.31.0"),
            ("requests".to_string(), "2.31.0".to_string())
        );
        assert_eq!(
            split_pep508_dep("celery"),
            ("celery".to_string(), "latest".to_string())
        );
    }

    #[test]
    fn test_extract_pep508_deps_from_toml() {
        let toml_content = r#"
[project]
name = "demo"
dependencies = ["fastapi==0.115.0", "click>=8.0", "no-version"]
"#;
        let parsed: TomlValue = toml::from_str(toml_content).unwrap();
        let deps = extract_pep508_deps_from_toml(&parsed);
        assert_eq!(deps.len(), 3);
        assert!(deps.iter().any(|(n, v)| n == "fastapi" && v == "0.115.0"));
        assert!(deps.iter().any(|(n, v)| n == "click" && v == "8.0"));
        assert!(deps.iter().any(|(n, v)| n == "no-version" && v == "latest"));
    }

    #[test]
    fn test_is_uv_workspace_root_detects_workspace() {
        let with_workspace = toml::from_str::<TomlValue>(
            r#"
[project]
name = "monorepo"

[tool.uv.workspace]
members = ["packages/*"]
"#,
        )
        .unwrap();
        assert!(is_uv_workspace_root(&with_workspace));

        let without_workspace = toml::from_str::<TomlValue>(
            r#"
[project]
name = "single"
dependencies = []
"#,
        )
        .unwrap();
        assert!(!is_uv_workspace_root(&without_workspace));
    }

    #[test]
    fn test_collect_uv_workspace_member_dirs_globs_and_excludes() {
        let temp = TempDir::new().unwrap();
        let root = temp.path();
        for sub in &[
            "services/api",
            "services/worker",
            "services/legacy",
            "packages/shared",
        ] {
            std::fs::create_dir_all(root.join(sub)).unwrap();
        }

        let toml_config: TomlValue = toml::from_str(
            r#"
[project]
name = "monorepo"

[tool.uv.workspace]
members = ["services/*", "packages/*"]
exclude = ["services/legacy"]
"#,
        )
        .unwrap();

        let dirs = collect_uv_workspace_member_dirs(root, &toml_config);
        let names: BTreeSet<String> = dirs
            .iter()
            .filter_map(|p| p.file_name().and_then(|n| n.to_str()).map(String::from))
            .collect();

        assert!(names.contains("api"));
        assert!(names.contains("worker"));
        assert!(names.contains("shared"));
        assert!(
            !names.contains("legacy"),
            "legacy was excluded but still surfaced"
        );
    }

    #[test]
    fn test_build_uv_workspace_attribution_root_and_members() {
        let temp = TempDir::new().unwrap();
        let root = temp.path();

        std::fs::write(
            root.join("pyproject.toml"),
            r#"
[project]
name = "monorepo-root"
dependencies = ["click>=8.0"]

[tool.uv.workspace]
members = ["services/*"]
"#,
        )
        .unwrap();

        let api = root.join("services/api");
        std::fs::create_dir_all(&api).unwrap();
        std::fs::write(
            api.join("pyproject.toml"),
            r#"
[project]
name = "api-service"
dependencies = ["fastapi==0.115.0", "click>=8.0"]
"#,
        )
        .unwrap();

        let worker = root.join("services/worker");
        std::fs::create_dir_all(&worker).unwrap();
        std::fs::write(
            worker.join("pyproject.toml"),
            r#"
[project]
name = "worker-service"
dependencies = ["celery>=5.0"]
"#,
        )
        .unwrap();

        let attribution =
            build_uv_workspace_attribution(root, root.join("pyproject.toml").to_str().unwrap());

        let click = attribution.get("click").expect("click attributed");
        assert!(click.contains("monorepo-root"));
        assert!(click.contains("api-service"));
        assert_eq!(click.len(), 2);

        let fastapi = attribution.get("fastapi").expect("fastapi attributed");
        assert_eq!(fastapi.iter().next().unwrap(), "api-service");

        let celery = attribution.get("celery").expect("celery attributed");
        assert_eq!(celery.iter().next().unwrap(), "worker-service");
    }

    #[test]
    fn test_build_uv_workspace_attribution_returns_empty_for_non_workspace() {
        let temp = TempDir::new().unwrap();
        std::fs::write(
            temp.path().join("pyproject.toml"),
            r#"
[project]
name = "single"
dependencies = ["click>=8.0"]
"#,
        )
        .unwrap();

        let attribution = build_uv_workspace_attribution(
            temp.path(),
            temp.path().join("pyproject.toml").to_str().unwrap(),
        );
        assert!(attribution.is_empty());
    }

    #[test]
    fn requirements_behind_an_extra_are_not_followed() {
        assert!(needs_extra("PySocks!=1.5.7,>=1.5.6; extra == \"socks\""));
        assert!(needs_extra(
            "pytest; python_version >= '3.8' and extra=='test'"
        ));
        assert!(!needs_extra("charset_normalizer<4,>=2"));
        assert!(!needs_extra(
            "importlib-metadata>=3.6; python_version < \"3.10\""
        ));
        assert!(!needs_extra("extras-helper>=1.0"));
    }

    #[test]
    fn pypi_license_prefers_the_pep_639_expression() {
        let info = serde_json::json!({
            "license": null,
            "license_expression": "BSD-3-Clause",
            "classifiers": ["License :: OSI Approved :: MIT License"]
        });
        assert_eq!(
            license_from_pypi_info(&info).as_deref(),
            Some("BSD-3-Clause")
        );
    }

    #[test]
    fn pypi_license_falls_back_to_the_field_then_a_classifier() {
        let info = serde_json::json!({ "license": "Apache 2.0", "classifiers": [] });
        assert_eq!(license_from_pypi_info(&info).as_deref(), Some("Apache 2.0"));

        let info = serde_json::json!({
            "license": "Copyright (c) 2020\nPermission is hereby granted...",
            "classifiers": [
                "Programming Language :: Python",
                "License :: OSI Approved :: MIT License"
            ]
        });
        assert_eq!(
            license_from_pypi_info(&info).as_deref(),
            Some("MIT License")
        );

        let info = serde_json::json!({ "license": "", "classifiers": ["License :: OSI Approved"] });
        assert_eq!(license_from_pypi_info(&info), None);
    }

    #[test]
    fn is_valid_pypi_name_accepts_pep508_names_and_rejects_paths_and_urls() {
        for valid in [
            "a",
            "unidecode",
            "requests",
            "typing-extensions",
            "Flask_SQLAlchemy",
            "zope.interface",
            "ruamel.yaml",
        ] {
            assert!(is_valid_pypi_name(valid), "expected valid: {valid}");
        }

        for invalid in [
            "",
            ".",
            "..",
            "./unidecode",
            "unidecode/",
            "libs/../unidecode",
            "../mypkg",
            "/opt/mypkg",
            r".\unidecode",
            "./unidecode[dev]",
            "git+https://github.com/psf/requests.git@main",
            "file:///opt/mypkg",
            "${INSTALL_ROOT}/mypkg.whl",
            "-e",
            "unidecode.",
        ] {
            assert!(!is_valid_pypi_name(invalid), "expected invalid: {invalid}");
        }
    }

    #[test]
    fn local_paths_never_query_pypi_for_license_or_dependencies() {
        let local_paths = [
            "./unidecode",
            "unidecode/",
            "libs/../unidecode",
            "./flask",
            "git+https://github.com/psf/requests.git",
        ];

        for path in local_paths {
            assert!(fetch_pypi_json(path, "latest").is_none(), "{path}");
            assert_eq!(fetch_license_from_pypi(path, "latest"), "Unknown", "{path}");
            assert_eq!(
                fetch_license_for_python_dependency(path, "latest", true),
                "Unknown",
                "{path}"
            );
            assert!(
                fetch_pypi_dependencies(path, "latest").unwrap().is_empty(),
                "{path}"
            );
        }

        let direct: Vec<(String, String)> = local_paths
            .iter()
            .map(|p| ((*p).to_string(), "latest".to_string()))
            .collect();
        let resolved = resolve_with_pypi(&direct, 3);
        let mut expected = direct;
        expected.sort();
        assert_eq!(resolved, expected);
    }

    #[test]
    fn local_paths_never_match_unrelated_site_packages() {
        let temp_dir = TempDir::new().unwrap();
        let site_packages = temp_dir.path().join("site-packages");
        let pkg_dir = site_packages.join("unidecode");
        fs::create_dir_all(&pkg_dir).unwrap();
        fs::write(
            pkg_dir.join("LICENSE"),
            "GNU GENERAL PUBLIC LICENSE\nVersion 2, June 1991\n",
        )
        .unwrap();
        let dist_info = site_packages.join("unidecode.dist-info");
        fs::create_dir_all(&dist_info).unwrap();
        fs::write(
            dist_info.join("METADATA"),
            "Name: unidecode\nLicense: GPL-2.0\n",
        )
        .unwrap();

        // Real package name still matches site-packages.
        assert_eq!(
            get_license_from_local_site_packages(std::slice::from_ref(&site_packages), "unidecode")
                .as_deref(),
            Some("GPL-2.0")
        );

        // Local paths must never resolve against an unrelated package in site-packages.
        for path in ["./unidecode", "unidecode/", "libs/../unidecode"] {
            assert_eq!(
                get_license_from_local_site_packages(std::slice::from_ref(&site_packages), path),
                None,
                "{path}"
            );
        }
    }

    #[test]
    fn local_path_requirements_read_local_folder_license_with_and_without_uv() {
        let temp_dir = TempDir::new().unwrap();
        let root = temp_dir.path();
        fs::create_dir_all(root.join("unidecode")).unwrap();
        fs::create_dir_all(root.join("libs")).unwrap();
        fs::write(
            root.join("unidecode/pyproject.toml"),
            "[project]\nname = \"unidecode\"\nversion = \"0.1\"\nlicense = \"MIT\"\n",
        )
        .unwrap();

        let config = FeludaConfig::default();
        let known = HashMap::new();

        for spec in ["./unidecode", "unidecode/", "libs/../unidecode"] {
            // Non-uv path: read_requirements -> resolve_with_pypi -> lookup_python_licenses
            let req_path = root.join("requirements.txt");
            fs::write(&req_path, format!("{spec}\n")).unwrap();
            let without_uv_deps = resolve_with_pypi(&read_requirements(&req_path, false), 3);
            assert_eq!(
                without_uv_deps,
                vec![(spec.to_string(), "latest".to_string())]
            );
            let without_uv = lookup_python_licenses(
                without_uv_deps,
                root,
                &HashMap::new(),
                &known,
                &config,
                false,
            );

            // uv path: parse_pip_compile_output -> lookup_python_licenses
            let uv_stdout = format!(
                "# This file was autogenerated by uv\n{spec}\n    # via -r requirements.txt\n"
            );
            let with_uv_deps = parse_pip_compile_output(&uv_stdout);
            assert_eq!(with_uv_deps, vec![(spec.to_string(), "latest".to_string())]);
            let with_uv =
                lookup_python_licenses(with_uv_deps, root, &HashMap::new(), &known, &config, false);

            assert_eq!(without_uv.len(), 1, "{spec}");
            assert_eq!(with_uv.len(), 1, "{spec}");
            for findings in [&without_uv, &with_uv] {
                assert_eq!(findings[0].name, spec);
                assert_eq!(findings[0].license.as_deref(), Some("MIT"), "{spec}");
                assert!(!findings[0].is_restrictive, "{spec}");
            }

            // Respects --no-local while still listing the path and never querying PyPI.
            let no_local_findings = lookup_python_licenses(
                vec![(spec.to_string(), "latest".to_string())],
                root,
                &HashMap::new(),
                &known,
                &config,
                true,
            );
            assert_eq!(no_local_findings.len(), 1);
            assert_eq!(no_local_findings[0].name, spec);
            assert_eq!(no_local_findings[0].license.as_deref(), Some("Unknown"));
        }
    }

    #[test]
    fn named_local_paths_read_the_folder_license_with_and_without_uv() {
        let temp_dir = TempDir::new().unwrap();
        let root = temp_dir.path();
        fs::create_dir_all(root.join("unidecode")).unwrap();
        fs::write(
            root.join("unidecode/pyproject.toml"),
            "[project]\nname = \"unidecode\"\nversion = \"0.1\"\nlicense = \"MIT\"\n",
        )
        .unwrap();
        let root_url = format!(
            "file:///{}",
            root.display()
                .to_string()
                .replace('\\', "/")
                .trim_start_matches('/')
        );
        let folder_url = format!("{root_url}/unidecode");
        let missing_url = format!("{root_url}/missing");
        let req_path = root.join("requirements.txt");

        for (line, spec, license) in [
            ("unidecode @ ./unidecode".to_string(), "./unidecode", "MIT"),
            ("unidecode@./unidecode".to_string(), "./unidecode", "MIT"),
            (
                "unidecode[dev] @ ./unidecode ; python_version >= '3.8'  # why".to_string(),
                "./unidecode",
                "MIT",
            ),
            (format!("unidecode @ {folder_url}"), &folder_url, "MIT"),
            (folder_url.clone(), &folder_url, "MIT"),
            ("unidecode @ ./missing".to_string(), "./missing", "Unknown"),
        ] {
            fs::write(&req_path, format!("{line}\n")).unwrap();
            let without_uv = resolve_with_pypi(&read_requirements(&req_path, false), 3);
            let with_uv = parse_pip_compile_output(&format!(
                "# This file was autogenerated by uv\n{line}\n    # via -r requirements.txt\n"
            ));
            for deps in [without_uv, with_uv] {
                assert_eq!(
                    deps,
                    vec![(spec.to_string(), "latest".to_string())],
                    "{line}"
                );
                let findings = lookup_python_licenses(
                    deps,
                    root,
                    &HashMap::new(),
                    &HashMap::new(),
                    &FeludaConfig::default(),
                    false,
                );
                assert_eq!(findings.len(), 1, "{line}");
                assert_eq!(findings[0].license.as_deref(), Some(license), "{line}");
            }
        }

        // conda's `pip freeze` names folders of the build machine, and a web
        // address is not a local path. Both keep the name.
        for line in [
            format!("numpy @ {missing_url}"),
            "numpy @ git+https://github.com/numpy/numpy.git".to_string(),
        ] {
            assert_eq!(
                parse_requirement_line(&line),
                Some(("numpy".to_string(), "latest".to_string())),
                "{line}"
            );
        }
    }

    #[test]
    fn local_path_requirements_handle_missing_dirs_urls_and_pyproject_formats() {
        let temp_dir = TempDir::new().unwrap();
        let root = temp_dir.path();

        // Missing folder (including libs/../unidecode when libs/ does not exist) -> Unknown, still listed.
        fs::create_dir_all(root.join("unidecode")).unwrap();
        fs::write(
            root.join("unidecode/pyproject.toml"),
            "[project]\nname = \"unidecode\"\nlicense = \"MIT\"\n",
        )
        .unwrap();
        assert_eq!(
            detect_local_python_package_license(root, "libs/../unidecode"),
            None
        );
        assert_eq!(
            detect_local_python_package_license(root, "./does-not-exist"),
            None
        );
        assert_eq!(
            detect_local_python_package_license(root, "git+https://github.com/psf/requests.git"),
            None
        );

        // Trailing extras on a local path.
        assert_eq!(
            detect_local_python_package_license(root, "./unidecode[dev]").as_deref(),
            Some("MIT")
        );

        // file:// URL pointing to a local directory.
        let file_url = format!("file://{}", root.join("unidecode").display());
        assert_eq!(
            detect_local_python_package_license(root, &file_url).as_deref(),
            Some("MIT")
        );

        // [project].license = { text = ... }
        let pkg_text = root.join("pkg_text");
        fs::create_dir_all(&pkg_text).unwrap();
        fs::write(
            pkg_text.join("pyproject.toml"),
            "[project]\nname = \"pkg-text\"\nlicense = { text = \"Apache-2.0\" }\n",
        )
        .unwrap();
        assert_eq!(
            detect_local_python_package_license(root, "./pkg_text").as_deref(),
            Some("Apache-2.0")
        );

        // [project].license = { file = ... } and parent-traversal rejection.
        fs::write(
            root.join("OUTSIDE_LICENSE"),
            "Permission is hereby granted, free of charge, to any person obtaining a copy of this software and associated documentation files (the \"Software\"), to deal in the Software without restriction",
        )
        .unwrap();
        let pkg_file = root.join("pkg_file");
        fs::create_dir_all(&pkg_file).unwrap();
        fs::write(
            pkg_file.join("CUSTOM_LICENSE.txt"),
            "Permission is hereby granted, free of charge, to any person obtaining a copy of this software and associated documentation files (the \"Software\"), to deal in the Software without restriction",
        )
        .unwrap();
        fs::write(
            pkg_file.join("pyproject.toml"),
            "[project]\nname = \"pkg-file\"\nlicense = { file = \"CUSTOM_LICENSE.txt\" }\n",
        )
        .unwrap();
        assert_eq!(
            detect_local_python_package_license(root, "./pkg_file").as_deref(),
            Some("MIT")
        );

        let pkg_escape = root.join("pkg_escape");
        fs::create_dir_all(&pkg_escape).unwrap();
        fs::write(
            pkg_escape.join("pyproject.toml"),
            "[project]\nname = \"pkg-escape\"\nlicense = { file = \"../OUTSIDE_LICENSE\" }\n",
        )
        .unwrap();
        assert_eq!(
            detect_local_python_package_license(root, "./pkg_escape"),
            None
        );

        // Fallback to LICENSE file when pyproject.toml has no license field.
        let pkg_lic = root.join("pkg_lic");
        fs::create_dir_all(&pkg_lic).unwrap();
        fs::write(
            pkg_lic.join("LICENSE"),
            "Permission is hereby granted, free of charge, to any person obtaining a copy of this software and associated documentation files (the \"Software\"), to deal in the Software without restriction",
        )
        .unwrap();
        assert_eq!(
            detect_local_python_package_license(root, "./pkg_lic").as_deref(),
            Some("MIT")
        );

        // [project].classifiers and [tool.poetry].license
        let pkg_cls = root.join("pkg_cls");
        fs::create_dir_all(&pkg_cls).unwrap();
        fs::write(
            pkg_cls.join("pyproject.toml"),
            "[project]\nname = \"pkg-cls\"\nclassifiers = [\"License :: OSI Approved :: BSD License\"]\n",
        )
        .unwrap();
        assert_eq!(
            detect_local_python_package_license(root, "./pkg_cls").as_deref(),
            Some("BSD License")
        );

        let pkg_poetry = root.join("pkg_poetry");
        fs::create_dir_all(&pkg_poetry).unwrap();
        fs::write(
            pkg_poetry.join("pyproject.toml"),
            "[tool.poetry]\nname = \"pkg-poetry\"\nlicense = \"ISC\"\n",
        )
        .unwrap();
        assert_eq!(
            detect_local_python_package_license(root, "./pkg_poetry").as_deref(),
            Some("ISC")
        );
    }

    #[test]
    fn resolve_with_pypi_keeps_the_pinned_version_in_either_manifest_order() {
        // requests states `urllib3>=1.21.1`, which parses to 1.21.1. Before the queue was FIFO, a
        // requirements file that listed requests first let that constraint replace the project's
        // own `urllib3==1.26.20` pin (the license was then looked up for the wrong version).
        let fetch = |name: &str, _version: &str| -> Result<Vec<(String, String)>, String> {
            Ok(match name {
                "requests" => vec![("urllib3".to_string(), "1.21.1".to_string())],
                _ => Vec::new(),
            })
        };

        let expected = vec![
            ("requests".to_string(), "2.32.3".to_string()),
            ("urllib3".to_string(), "1.26.20".to_string()),
        ];

        for direct in [
            vec![
                ("requests".to_string(), "2.32.3".to_string()),
                ("urllib3".to_string(), "1.26.20".to_string()),
            ],
            vec![
                ("urllib3".to_string(), "1.26.20".to_string()),
                ("requests".to_string(), "2.32.3".to_string()),
            ],
        ] {
            assert_eq!(resolve_with_pypi_using(&direct, 10, fetch), expected);
        }
    }
}
