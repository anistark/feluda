use rayon::prelude::*;
use regex::Regex;
use reqwest::blocking::Client;
use serde::Deserialize;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::OnceLock;
use std::time::Duration;

use crate::config::FeludaConfig;
use crate::debug::{log, log_debug, log_error, LogLevel};
use crate::licenses::{
    detect_license_in_dir, fetch_licenses_from_github, is_license_restrictive, License,
    LicenseCompatibility, LicenseInfo,
};
use crate::purl::Ecosystem;

/// Go module names to exclude from dependency analysis
/// These are special Go directives and built-in modules, not actual dependencies
const EXCLUDED_GO_MODULES: &[&str] = &["go", "toolchain"];

/// Go package information
#[derive(Debug)]
pub struct GoPackages {
    pub name: String,
    pub version: String,
}

/// Analyze the licenses of Go dependencies
pub fn analyze_go_licenses(
    go_mod_path: &str,
    config: &FeludaConfig,
    no_local: bool,
) -> Vec<LicenseInfo> {
    log(
        LogLevel::Info,
        &format!("Analyzing Go dependencies from: {go_mod_path}"),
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

    let all_deps = resolve_go_mod_dependencies(go_mod_path, config);
    let licenses = lookup_go_licenses(all_deps, &known_licenses, config, no_local);

    log(
        LogLevel::Info,
        &format!("Found {} Go dependencies with licenses", licenses.len()),
    );
    licenses
}

/// A parsed `replace` directive from `go.mod` or `go.work`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GoReplace {
    pub old_path: String,
    pub old_version: Option<String>,
    pub new_path: String,
    pub new_version: Option<String>,
}

/// Every module a go.mod pulls in, direct and transitive, as `(name, version)`.
fn resolve_go_mod_dependencies(go_mod_path: &str, config: &FeludaConfig) -> Vec<(String, String)> {
    resolve_go_mod_dependencies_with_replaces(go_mod_path, config, None, &[])
}

fn resolve_go_mod_dependencies_with_replaces(
    go_mod_path: &str,
    config: &FeludaConfig,
    workspace_mod_replaces: Option<&[GoReplace]>,
    work_replaces: &[GoReplace],
) -> Vec<(String, String)> {
    let content = match fs::read_to_string(go_mod_path) {
        Ok(content) => content,
        Err(err) => {
            log_error(&format!("Failed to read go.mod file: {go_mod_path}"), &err);
            return Vec::new();
        }
    };

    let direct_dependencies = get_go_dependencies(&content);
    log(
        LogLevel::Info,
        &format!("Found {} direct Go dependencies", direct_dependencies.len()),
    );
    log_debug("Direct Go dependencies", &direct_dependencies);

    // Try to resolve all dependencies using go mod graph
    let max_depth = config.dependencies.max_depth;
    log(
        LogLevel::Info,
        &format!("Using max dependency depth: {max_depth}"),
    );
    let deps = resolve_go_dependencies(go_mod_path, &direct_dependencies, max_depth);

    match workspace_mod_replaces {
        Some(mod_replaces) => apply_go_replaces(deps, mod_replaces, work_replaces),
        None => {
            let mod_replaces = parse_go_replaces(&content);
            apply_go_replaces(deps, &mod_replaces, work_replaces)
        }
    }
}

/// Look up each module's license on the shared lookup pool, keeping the order of `deps`.
fn lookup_go_licenses(
    deps: Vec<(String, String)>,
    known_licenses: &HashMap<String, License>,
    config: &FeludaConfig,
    no_local: bool,
) -> Vec<LicenseInfo> {
    // Asked once for the whole list: `go env` is a process spawn per call.
    let module_cache = if no_local {
        None
    } else {
        get_gomodcache_path()
    };

    crate::languages::with_lookup_pool(config, || {
        deps.into_par_iter()
            .map(|(name, version)| {
                log(
                    LogLevel::Info,
                    &format!("Processing dependency: {name} ({version})"),
                );

                let license = Some(fetch_license_for_go_module(
                    module_cache.as_deref(),
                    &name,
                    &version,
                ));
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
                    ecosystem: Ecosystem::Golang,
                    sub_project: None,
                    qualifiers: Default::default(),
                    stated_license: None,
                }
            })
            .collect()
    })
}

fn resolve_go_workspace_dependencies(
    workspace_root: &std::path::Path,
    config: &FeludaConfig,
) -> BTreeMap<(String, String), BTreeSet<String>> {
    let go_work_path = workspace_root.join("go.work");
    log(
        LogLevel::Info,
        &format!("Reading Go workspace file: {}", go_work_path.display()),
    );

    let content = match fs::read_to_string(&go_work_path) {
        Ok(c) => c,
        Err(err) => {
            log_error(
                &format!("Failed to read go.work: {}", go_work_path.display()),
                &err,
            );
            return BTreeMap::new();
        }
    };

    let use_dirs = parse_go_work_use_directives(&content);
    let work_replaces = parse_go_replaces(&content);
    log(
        LogLevel::Info,
        &format!(
            "go.work has {} use directives and {} replace directives",
            use_dirs.len(),
            work_replaces.len()
        ),
    );
    log_debug("go.work use directives", &use_dirs);

    if use_dirs.is_empty() {
        log(
            LogLevel::Warn,
            "go.work has no use directives; nothing to scan",
        );
        return BTreeMap::new();
    }

    // Modules listed in go.work are part of the project, regardless of the version required.
    let workspace_modules: HashSet<String> = use_dirs
        .iter()
        .filter_map(|rel_dir| read_go_module_name(&workspace_root.join(rel_dir).join("go.mod")))
        .collect();

    // In Go workspaces, a `replace` directive in any member's go.mod applies across the whole
    // workspace; collect them once and pass them to every member.
    let mut member_replaces: Vec<GoReplace> = use_dirs
        .iter()
        .flat_map(|rel_dir| {
            let member_go_mod = workspace_root.join(rel_dir).join("go.mod");
            fs::read_to_string(&member_go_mod)
                .map(|c| parse_go_replaces(&c))
                .unwrap_or_default()
        })
        .collect();

    // Go uses the workspace folder for its own members and ignores member go.mod replacements.
    member_replaces.retain(|replace| !workspace_modules.contains(&replace.old_path));

    // Members resolve their graphs side by side; each is a `go mod graph` of its own.
    let member_deps: Vec<(String, Vec<(String, String)>)> = use_dirs
        .par_iter()
        .filter_map(|rel_dir| {
            let member_path = workspace_root.join(rel_dir);
            let member_go_mod = member_path.join("go.mod");
            if !member_go_mod.exists() {
                log(
                    LogLevel::Warn,
                    &format!(
                        "go.work member missing go.mod, skipping: {}",
                        member_go_mod.display()
                    ),
                );
                return None;
            }
            crate::unreadable::check(&member_go_mod);

            let member_name =
                read_go_module_name(&member_go_mod).unwrap_or_else(|| rel_dir.clone());
            log(
                LogLevel::Info,
                &format!(
                    "Scanning workspace member '{}' at {}",
                    member_name,
                    member_path.display()
                ),
            );

            let Some(member_path_str) = member_go_mod.to_str() else {
                log(LogLevel::Error, "Failed to convert member go.mod to string");
                return None;
            };

            let deps = resolve_go_mod_dependencies_with_replaces(
                member_path_str,
                config,
                Some(&member_replaces),
                &work_replaces,
            );
            log(
                LogLevel::Info,
                &format!("Member '{}' contributed {} deps", member_name, deps.len()),
            );
            Some((member_name, deps))
        })
        .collect();

    // A module several members require is looked up once and listed under all of them.
    let mut members_of: BTreeMap<(String, String), BTreeSet<String>> = BTreeMap::new();
    for (member_name, deps) in member_deps {
        for dep in deps {
            if workspace_modules.contains(&dep.0) {
                continue;
            }
            members_of
                .entry(dep)
                .or_default()
                .insert(member_name.clone());
        }
    }

    members_of
}

/// Analyze a Go workspace (go.work) by scanning each `use` directory's go.mod and
/// attributing every dependency to the workspace member it belongs to. Deps shared by
/// multiple members are listed under all of them.
pub fn analyze_go_workspace_licenses(
    workspace_root: &std::path::Path,
    config: &FeludaConfig,
    no_local: bool,
) -> Vec<LicenseInfo> {
    let members_of = resolve_go_workspace_dependencies(workspace_root, config);
    if members_of.is_empty() {
        return Vec::new();
    }

    let known_licenses = match fetch_licenses_from_github() {
        Ok(licenses) => licenses,
        Err(err) => {
            log_error("Failed to fetch licenses from GitHub", &err);
            HashMap::new()
        }
    };

    let (deps, members): (Vec<_>, Vec<_>) = members_of.into_iter().unzip();
    let mut result = lookup_go_licenses(deps, &known_licenses, config, no_local);
    for (info, members) in result.iter_mut().zip(members) {
        info.sub_project = Some(members.into_iter().collect::<Vec<_>>().join(", "));
    }

    log(
        LogLevel::Info,
        &format!(
            "Go workspace analysis produced {} unique deps",
            result.len()
        ),
    );

    result
}

/// Parse `use (...)` and bare `use ./path` directives from go.work content.
pub fn parse_go_work_use_directives(content: &str) -> Vec<String> {
    let mut result = Vec::new();
    let stripped = strip_go_line_comments(content);

    let mut iter = stripped.lines().peekable();
    while let Some(raw) = iter.next() {
        let line = raw.trim();
        if line.is_empty() {
            continue;
        }

        if let Some(rest) = line.strip_prefix("use") {
            let rest = rest.trim();
            if let Some(stripped) = rest.strip_prefix('(') {
                let mut block = String::from(stripped);
                if !rest.ends_with(')') {
                    for inner in iter.by_ref() {
                        let l = inner.trim();
                        if l == ")" || l.ends_with(')') {
                            block.push(' ');
                            block.push_str(l.trim_end_matches(')'));
                            break;
                        }
                        block.push(' ');
                        block.push_str(l);
                    }
                } else {
                    block = block.trim_end_matches(')').to_string();
                }
                for tok in block.split_whitespace() {
                    let t = tok.trim_matches(|c: char| c == '"' || c == ',');
                    if !t.is_empty() && t != "(" && t != ")" {
                        result.push(t.to_string());
                    }
                }
            } else if !rest.is_empty() {
                let t = rest.trim_matches(|c: char| c == '"' || c == ',');
                if !t.is_empty() {
                    result.push(t.to_string());
                }
            }
        }
    }

    result
}

/// Read the `module` declaration from a go.mod file.
pub fn read_go_module_name(go_mod_path: &std::path::Path) -> Option<String> {
    let content = fs::read_to_string(go_mod_path).ok()?;
    for line in content.lines() {
        let line = strip_go_line_comment(line).trim();
        if let Some(rest) = line.strip_prefix("module") {
            let name = rest.trim().trim_matches('"').to_string();
            if !name.is_empty() {
                return Some(name);
            }
        }
    }
    None
}

fn strip_go_line_comments(content: &str) -> String {
    content
        .lines()
        .map(strip_go_line_comment)
        .collect::<Vec<_>>()
        .join("\n")
}

fn strip_go_line_comment(line: &str) -> &str {
    let bytes = line.as_bytes();
    let mut in_quotes = false;
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'\\' if in_quotes => {
                i += 2;
                continue;
            }
            b'"' => in_quotes = !in_quotes,
            b'/' if !in_quotes && i + 1 < bytes.len() && bytes[i + 1] == b'/' => {
                return &line[..i];
            }
            _ => {}
        }
        i += 1;
    }
    line
}

fn split_go_tokens(text: &str) -> Vec<String> {
    let mut tokens = Vec::new();
    let mut chars = text.chars().peekable();
    while let Some(&ch) = chars.peek() {
        if ch.is_whitespace() {
            chars.next();
            continue;
        }
        if ch == '"' {
            chars.next();
            let mut token = String::new();
            while let Some(c) = chars.next() {
                if c == '\\' {
                    if let Some(escaped) = chars.next() {
                        token.push(escaped);
                    }
                } else if c == '"' {
                    break;
                } else {
                    token.push(c);
                }
            }
            tokens.push(token);
        } else {
            let mut token = String::new();
            while let Some(&c) = chars.peek() {
                if c.is_whitespace() {
                    break;
                }
                token.push(c);
                chars.next();
            }
            tokens.push(token);
        }
    }
    tokens
}

fn parse_go_replace_spec(spec: &str) -> Option<GoReplace> {
    let (lhs, rhs) = spec.split_once("=>")?;
    let lhs_tokens = split_go_tokens(lhs);
    let rhs_tokens = split_go_tokens(rhs);

    let (old_path, old_version) = match lhs_tokens.as_slice() {
        [path] => (path.clone(), None),
        [path, version] => (path.clone(), Some(version.clone())),
        _ => return None,
    };

    let (new_path, new_version) = match rhs_tokens.as_slice() {
        [path] => (path.clone(), None),
        [path, version] => (path.clone(), Some(version.clone())),
        _ => return None,
    };

    Some(GoReplace {
        old_path,
        old_version,
        new_path,
        new_version,
    })
}

/// Parse `replace (...)` blocks and single-line `replace ...` directives from `go.mod` or `go.work`.
pub fn parse_go_replaces(content: &str) -> Vec<GoReplace> {
    let mut replaces = Vec::new();
    let mut in_block = false;

    for raw in content.lines() {
        let line = strip_go_line_comment(raw).trim();
        if line.is_empty() {
            continue;
        }

        if in_block {
            if let Some(before_close) = line.strip_suffix(')') {
                in_block = false;
                let inner = before_close.trim();
                if !inner.is_empty() {
                    if let Some(r) = parse_go_replace_spec(inner) {
                        replaces.push(r);
                    }
                }
            } else if let Some(r) = parse_go_replace_spec(line) {
                replaces.push(r);
            }
            continue;
        }

        let Some(rest) = line.strip_prefix("replace") else {
            continue;
        };
        if !rest.is_empty() && !rest.starts_with(|c: char| c.is_whitespace() || c == '(') {
            continue;
        }
        let rest = rest.trim();
        if let Some(after_open) = rest.strip_prefix('(') {
            let after_open = after_open.trim();
            if let Some(before_close) = after_open.strip_suffix(')') {
                let inner = before_close.trim();
                if !inner.is_empty() {
                    if let Some(r) = parse_go_replace_spec(inner) {
                        replaces.push(r);
                    }
                }
            } else {
                in_block = true;
                if !after_open.is_empty() {
                    if let Some(r) = parse_go_replace_spec(after_open) {
                        replaces.push(r);
                    }
                }
            }
        } else if let Some(r) = parse_go_replace_spec(rest) {
            replaces.push(r);
        }
    }

    replaces
}

fn is_go_directory_replacement(path: &str) -> bool {
    path.starts_with('.')
        || path.starts_with('/')
        || path.starts_with('\\')
        || path
            .as_bytes()
            .get(1..3)
            .is_some_and(|drive| drive == b":\\" || drive == b":/")
}

struct GoReplaceIndex {
    exact: HashMap<(String, String), Option<(String, String)>>,
    any_version: HashMap<String, Option<(String, String)>>,
}

impl GoReplaceIndex {
    fn from_replaces(replaces: &[GoReplace]) -> Self {
        let mut exact = HashMap::new();
        let mut any_version = HashMap::new();

        for r in replaces {
            let target = match &r.new_version {
                Some(ver) if !is_go_directory_replacement(&r.new_path) => {
                    Some((r.new_path.clone(), ver.clone()))
                }
                _ => None,
            };
            match &r.old_version {
                Some(old_ver) => {
                    exact.insert((r.old_path.clone(), old_ver.clone()), target);
                }
                None => {
                    any_version.insert(r.old_path.clone(), target);
                }
            }
        }

        Self { exact, any_version }
    }

    fn lookup(&self, name: &str, version: &str) -> Option<&Option<(String, String)>> {
        self.exact
            .get(&(name.to_string(), version.to_string()))
            .or_else(|| self.any_version.get(name))
    }
}

/// Apply Go `replace` directives from `go.mod` files with `go.work` overrides taking precedence.
///
/// A module replacement takes over the coordinates; a directory replacement leaves the original
/// module and version intact. Any matching rule in `work_replaces` (`go.work`) wins over
/// `mod_replaces` (`go.mod`), even when the `go.mod` rule specifies an exact version and the
/// `go.work` rule is version-agnostic. Within each layer, version-specific replacements take
/// precedence over version-agnostic ones.
pub fn apply_go_replaces(
    deps: Vec<(String, String)>,
    mod_replaces: &[GoReplace],
    work_replaces: &[GoReplace],
) -> Vec<(String, String)> {
    if mod_replaces.is_empty() && work_replaces.is_empty() {
        return deps;
    }

    let work = GoReplaceIndex::from_replaces(work_replaces);
    let mods = GoReplaceIndex::from_replaces(mod_replaces);

    let mut seen = HashSet::new();
    let mut result = Vec::with_capacity(deps.len());
    for (name, version) in deps {
        let replacement = work
            .lookup(&name, &version)
            .or_else(|| mods.lookup(&name, &version));
        let resolved = match replacement {
            Some(Some((new_name, new_ver))) => (new_name.clone(), new_ver.clone()),
            _ => (name, version),
        };
        if seen.insert(resolved.clone()) {
            result.push(resolved);
        }
    }
    result
}

/// Parse Go dependencies from go.mod content
pub fn get_go_dependencies(content: &str) -> Vec<GoPackages> {
    log(LogLevel::Info, "Parsing Go dependencies");

    let re_comment = match Regex::new(r"(?m)^(.*?)\s*(//|#).*?$") {
        Ok(re) => re,
        Err(err) => {
            log_error("Failed to compile comment regex", &err);
            return Vec::new();
        }
    };

    let cleaned = re_comment.replace_all(content, "$1");

    let re = match Regex::new(
        r"require\s*(?:\(\s*)?((?:[\w./-]+\s+v[\d][\w\d.-]+(?:-\w+)?(?:\+\w+)?\s*)+)\)?",
    ) {
        Ok(re) => re,
        Err(err) => {
            log_error("Failed to compile require regex", &err);
            return Vec::new();
        }
    };

    let re_dependency = match Regex::new(r"([\w./-]+)\s+(v[\d]+(?:\.\d+)*(?:-\S+)?)") {
        Ok(re) => re,
        Err(err) => {
            log_error("Failed to compile dependency regex", &err);
            return Vec::new();
        }
    };

    let mut dependency = vec![];
    for cap in re.captures_iter(&cleaned) {
        let dependency_block = &cap[1];
        log_debug("Dependency block", &dependency_block);

        for dep_cap in re_dependency.captures_iter(dependency_block) {
            let name = dep_cap[1].to_string();
            let version = dep_cap[2].to_string();

            // Skip excluded Go modules
            if is_excluded_go_module(&name) {
                log(
                    LogLevel::Info,
                    &format!("Skipping excluded Go module: {name} ({version})"),
                );
                continue;
            }

            log(
                LogLevel::Info,
                &format!("Found Go dependency: {name} ({version})"),
            );

            dependency.push(GoPackages { name, version });
        }
    }

    log(
        LogLevel::Info,
        &format!("Parsed {} Go dependencies", dependency.len()),
    );
    dependency
}

/// Resolve all Go dependencies
fn resolve_go_dependencies(
    go_mod_path: &str,
    direct_deps: &[GoPackages],
    max_depth: u32,
) -> Vec<(String, String)> {
    log(
        LogLevel::Info,
        &format!("Resolving Go dependencies (including transitive up to depth {max_depth})"),
    );

    // go mod graph for complete dependency resolution
    if let Ok(go_deps) = resolve_with_go_mod_graph(go_mod_path, max_depth) {
        if !go_deps.is_empty() {
            log(
                LogLevel::Info,
                &format!(
                    "Resolved {} dependencies using go mod graph (depth {})",
                    go_deps.len(),
                    max_depth
                ),
            );
            return go_deps;
        }
    }

    // Direct dependencies in case go mod graph fails
    log(
        LogLevel::Info,
        "Falling back to direct dependencies only (go mod graph not available)",
    );
    direct_deps
        .iter()
        .map(|dep| (dep.name.clone(), dep.version.clone()))
        .collect()
}

/// Resolve dependencies using go mod graph with depth limit
fn resolve_with_go_mod_graph(
    go_mod_path: &str,
    max_depth: u32,
) -> Result<Vec<(String, String)>, String> {
    let project_dir = Path::new(go_mod_path)
        .parent()
        .ok_or("Cannot determine project directory")?;

    log(
        LogLevel::Info,
        &format!("Attempting to resolve dependencies with go mod graph (max depth: {max_depth})"),
    );

    // Run go mod graph to get dependency graph
    let output = crate::command::list(
        "go mod graph",
        Command::new("go")
            .args(["mod", "graph"])
            .current_dir(project_dir),
    )
    .map_err(|e| format!("Failed to run go mod graph: {e}"))?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(format!("go mod graph failed: {stderr}"));
    }

    let stdout_str = String::from_utf8_lossy(&output.stdout);
    let deps = parse_go_mod_graph_output(&stdout_str, max_depth);

    log(
        LogLevel::Info,
        &format!(
            "Resolved {} dependencies from go mod graph output",
            deps.len()
        ),
    );

    Ok(deps)
}

/// Parse go mod graph output to extract dependencies with depth awareness
fn parse_go_mod_graph_output(output: &str, max_depth: u32) -> Vec<(String, String)> {
    let mut all_deps = HashMap::new();
    let mut depth_map = HashMap::new();
    let mut edges = HashMap::new();

    log(
        LogLevel::Info,
        &format!("Parsing go mod graph with max depth {max_depth}"),
    );

    // Collect all edges and modules
    for line in output.lines() {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }

        if let Some((from, to)) = line.split_once(' ') {
            let from = from.trim();
            let to = to.trim();

            // Only the module being scanned has no version, and it is not its own dependency
            if from.contains('@') {
                if let Some((from_name, from_version)) = parse_go_module_version(from) {
                    keep_newest_version(&mut all_deps, from_name, from_version);
                }
            }

            if let Some((to_name, to_version)) = parse_go_module_version(to) {
                keep_newest_version(&mut all_deps, to_name, to_version);

                // Track edges for depth calculation
                edges
                    .entry(from.to_string())
                    .or_insert_with(Vec::new)
                    .push(to.to_string());
            }
        }
    }

    // Find root modules
    let mut roots = HashSet::new();
    let mut destinations = HashSet::new();

    for line in output.lines() {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }

        if let Some((from, to)) = line.split_once(' ') {
            let from = from.trim();
            let to = to.trim();
            roots.insert(from.to_string());
            destinations.insert(to.to_string());
        }
    }

    let mut root_modules: Vec<_> = roots.difference(&destinations).collect();
    root_modules.sort_unstable();

    // Traverse breadth-first across all roots so the first visit is at the shortest depth.
    // A longer path must not mark a module visited before its shorter path is explored.
    let mut queue = VecDeque::new();
    let mut visited = HashSet::new();

    for root in root_modules {
        queue.push_back((root.clone(), 0u32));
        depth_map.insert(root.clone(), 0);
    }

    let mut depth_stats = HashMap::new();

    while let Some((current, depth)) = queue.pop_front() {
        if visited.contains(&current) || depth >= max_depth {
            if depth >= max_depth {
                log(
                    LogLevel::Info,
                    &format!("Skipping {current} - exceeded max depth {max_depth}"),
                );
            }
            continue;
        }

        visited.insert(current.clone());
        depth_map.insert(current.clone(), depth);

        // Track depth statistics
        *depth_stats.entry(depth).or_insert(0) += 1;

        // Add children to queue
        if let Some(children) = edges.get(&current) {
            for child in children {
                if !visited.contains(child) && depth + 1 < max_depth {
                    queue.push_back((child.clone(), depth + 1));
                }
            }
        }
    }

    // Filter dependencies based on depth limit
    let mut filtered_deps: Vec<(String, String)> = all_deps
        .into_iter()
        .filter(|(name, _version)| {
            // Find the full module name in depth_map
            for (module_full, depth) in &depth_map {
                if let Some((module_name, _)) = parse_go_module_version(module_full) {
                    if module_name == *name && *depth < max_depth {
                        return true;
                    }
                }
            }
            false
        })
        .collect();
    // `all_deps` is a HashMap; sorted, two runs over the same graph report the same order.
    filtered_deps.sort();

    // Log depth statistics
    for depth in 0..max_depth {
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
            "Go mod graph resolution completed. Total dependencies: {} (explored up to depth {})",
            filtered_deps.len(),
            max_depth
        ),
    );

    filtered_deps
}

/// Record a module version from the graph unless a newer one is already known.
///
/// The graph names every version some module asks for. Go builds with the highest of them
/// (minimal version selection), so that is the one whose license counts.
fn keep_newest_version(deps: &mut HashMap<String, String>, name: String, version: String) {
    let parse = |v: &str| semver::Version::parse(v.strip_prefix('v').unwrap_or(v)).ok();
    match deps.get(&name) {
        Some(known) if parse(known) >= parse(&version) => {}
        _ => {
            deps.insert(name, version);
        }
    }
}

/// Check if a module name should be excluded from dependency analysis
fn is_excluded_go_module(module_name: &str) -> bool {
    EXCLUDED_GO_MODULES.contains(&module_name)
}

/// Parse Go module string to extract name and version
fn parse_go_module_version(module_str: &str) -> Option<(String, String)> {
    // Handle formats like: github.com/user/repo@v1.2.3 or github.com/user/repo@v1.2.3-0.20210101000000-abcdef123456
    if let Some(at_pos) = module_str.rfind('@') {
        let name = module_str[..at_pos].to_string();
        let version = module_str[at_pos + 1..].to_string();

        // Filter out excluded Go modules
        if is_excluded_go_module(&name) {
            return None;
        }

        Some((name, version))
    } else {
        // Handle cases without version
        let module_name = module_str.to_string();

        // Filter out excluded Go modules
        if is_excluded_go_module(&module_name) {
            return None;
        }

        Some((module_name, "unknown".to_string()))
    }
}

/// Fetch the license for a Go dependency, trying the Go module cache first, then the pkg.go.dev API
pub fn fetch_license_for_go_dependency(
    name: impl Into<String>,
    version: impl Into<String>,
    no_local: bool,
) -> String {
    let module_cache = if no_local {
        None
    } else {
        get_gomodcache_path()
    };
    fetch_license_for_go_module(module_cache.as_deref(), &name.into(), &version.into())
}

/// [`fetch_license_for_go_dependency`] against a module cache the caller already located, so a
/// list of modules asks `go env` once rather than once per module.
fn fetch_license_for_go_module(module_cache: Option<&Path>, name: &str, version: &str) -> String {
    if let Some(license) =
        module_cache.and_then(|cache| get_license_from_go_module_cache(cache, name, version))
    {
        log(
            LogLevel::Info,
            &format!("Found license in Go module cache for {name}: {license}"),
        );
        return license;
    }

    fetch_license_from_pkgsite_api(name, version)
}

fn get_license_from_go_module_cache(
    module_cache: &Path,
    package_name: &str,
    version: &str,
) -> Option<String> {
    let exact_path = build_module_cache_path(module_cache, package_name, version);
    if let Some(license) = detect_license_in_dir(&exact_path) {
        return Some(license);
    }
    find_license_in_any_version(module_cache, package_name)
}

pub(crate) fn get_gomodcache_path() -> Option<PathBuf> {
    if let Ok(output) =
        crate::command::lookup("go env", Command::new("go").args(["env", "GOMODCACHE"]))
    {
        if output.status.success() {
            let path = String::from_utf8_lossy(&output.stdout).trim().to_string();
            if !path.is_empty() {
                let path_buf = PathBuf::from(&path);
                if path_buf.exists() {
                    return Some(path_buf);
                }
            }
        }
    }

    let home_dir = std::env::var("HOME")
        .or_else(|_| std::env::var("USERPROFILE"))
        .ok()?;

    let gopath = std::env::var("GOPATH").unwrap_or_else(|_| format!("{home_dir}/go"));
    let fallback = Path::new(&gopath).join("pkg").join("mod");
    if fallback.exists() {
        Some(fallback)
    } else {
        None
    }
}

pub(crate) fn escape_go_module_path(module: &str) -> String {
    let mut escaped = String::with_capacity(module.len());
    for ch in module.chars() {
        match ch {
            '!' => escaped.push_str("!!"),
            'A'..='Z' => {
                escaped.push('!');
                escaped.extend(ch.to_lowercase());
            }
            _ => escaped.push(ch),
        }
    }
    escaped
}

pub(crate) fn build_module_cache_path(root: &Path, module: &str, version: &str) -> PathBuf {
    let escaped = escape_go_module_path(module);
    root.join(format!("{escaped}@{version}"))
}

fn find_license_in_any_version(root: &Path, module: &str) -> Option<String> {
    let escaped = escape_go_module_path(module);
    let prefix = format!("{escaped}@");
    if let Ok(entries) = fs::read_dir(root) {
        for entry in entries.flatten() {
            let path = entry.path();
            if let Some(file_name) = path.file_name().and_then(|s| s.to_str()) {
                if file_name.starts_with(&prefix) {
                    if let Some(license) = detect_license_in_dir(&path) {
                        return Some(license);
                    }
                }
            }
        }
    }
    None
}

// TODO: pkg.go.dev's JSON API is still in beta; move to the stable prefix (`/v1/`) once it
// ships. Tracked upstream in https://github.com/golang/go/issues/76718.
const PKGSITE_API_BASE: &str = "https://pkg.go.dev/v1beta";

/// A single license entry from the pkg.go.dev module endpoint
#[derive(Deserialize, Debug)]
#[serde(rename_all = "camelCase")]
pub(crate) struct PkgsiteLicense {
    /// Detected SPDX identifiers, or `UNKNOWN` when pkg.go.dev can't recognize the license
    #[serde(default)]
    pub types: Vec<String>,
    #[serde(default)]
    pub file_path: String,
    /// Full license text; empty when the module is not redistributable
    #[serde(default)]
    pub contents: String,
}

#[derive(Deserialize, Debug)]
struct PkgsiteModule {
    #[serde(default)]
    licenses: Vec<PkgsiteLicense>,
}

/// Fetch a module's license entries from the official pkg.go.dev API.
///
/// Tries the exact version first and falls back to the latest version, since pkg.go.dev
/// doesn't index every pseudo-version that appears in go.mod files. A host that is busy or not
/// answering gets no second request for latest: it has already had its retries.
pub(crate) fn fetch_pkgsite_module_licenses(
    name: &str,
    version: &str,
) -> Option<Vec<PkgsiteLicense>> {
    let client = pkgsite_client()?;

    if !version.is_empty() && version != "unknown" {
        match fetch_pkgsite_module_version(client, name, Some(version)) {
            Pkgsite::Licenses(licenses) => return Some(licenses),
            Pkgsite::Unavailable => return None,
            Pkgsite::NoEntry => log(
                LogLevel::Warn,
                &format!("pkg.go.dev has no entry for {name}@{version}, falling back to latest"),
            ),
        }
    }
    match fetch_pkgsite_module_version(client, name, None) {
        Pkgsite::Licenses(licenses) => Some(licenses),
        Pkgsite::NoEntry | Pkgsite::Unavailable => None,
    }
}

/// What pkg.go.dev said about one module version.
enum Pkgsite {
    Licenses(Vec<PkgsiteLicense>),
    /// Any other answer: not indexed, or a response that did not parse.
    NoEntry,
    /// Still busy after `http_stats` retried, or no answer at all.
    Unavailable,
}

/// One pkg.go.dev client for the process, so lookups reuse its connections.
fn pkgsite_client() -> Option<&'static Client> {
    static CLIENT: OnceLock<Option<Client>> = OnceLock::new();
    CLIENT
        .get_or_init(|| {
            crate::http_stats::client_builder()
                .user_agent(concat!(
                    "feluda/",
                    env!("CARGO_PKG_VERSION"),
                    " (+https://github.com/anistark/feluda)"
                ))
                .timeout(Duration::from_secs(10))
                .build()
                .inspect_err(|err| log_error("Failed to build HTTP client", err))
                .ok()
        })
        .as_ref()
}

/// Query the pkg.go.dev module endpoint for one version (`None` means latest).
///
/// pkg.go.dev answers bursts with 429; `http_stats::send` asks again on those, honouring
/// `Retry-After`.
fn fetch_pkgsite_module_version(client: &Client, name: &str, version: Option<&str>) -> Pkgsite {
    let mut api_url = format!("{PKGSITE_API_BASE}/module/{name}?licenses=true");
    if let Some(version) = version {
        // '+' (as in v2.0.0+incompatible) would decode as a space in a query string
        let encoded = version.replace('+', "%2B");
        api_url.push_str(&format!("&version={encoded}"));
    }
    log(
        LogLevel::Info,
        &format!("Fetching license from pkg.go.dev API: {api_url}"),
    );

    let response = match crate::http_stats::send(&api_url, || client.get(&api_url).send()) {
        Ok(response) => response,
        Err(err) => {
            log_error(&format!("Failed to fetch metadata for {name}"), &err);
            return Pkgsite::Unavailable;
        }
    };
    let status = response.status();
    log(
        LogLevel::Info,
        &format!("pkg.go.dev API response status: {status}"),
    );

    if crate::http_stats::is_busy(status) {
        log(
            LogLevel::Warn,
            &format!("pkg.go.dev still answered {status} for {name} after retrying"),
        );
        return Pkgsite::Unavailable;
    }
    if !status.is_success() {
        log(
            LogLevel::Warn,
            &format!("Unexpected HTTP status: {status} for {name}"),
        );
        return Pkgsite::NoEntry;
    }
    match response.json::<PkgsiteModule>() {
        Ok(module) => Pkgsite::Licenses(module.licenses),
        Err(err) => {
            log_error(&format!("Failed to parse API response for {name}"), &err);
            Pkgsite::NoEntry
        }
    }
}

fn fetch_license_from_pkgsite_api(name: &str, version: &str) -> String {
    fetch_pkgsite_module_licenses(name, version)
        .and_then(|licenses| license_expression_from_pkgsite(&licenses))
        .unwrap_or_else(|| "Unknown".into())
}

/// Collapse pkg.go.dev license entries into a single SPDX-style expression.
///
/// A module can carry several license files (and a file can match several licenses); they
/// all apply to parts of the module, so distinct identifiers are joined with `AND`.
fn license_expression_from_pkgsite(licenses: &[PkgsiteLicense]) -> Option<String> {
    let mut types: Vec<&str> = Vec::new();
    for license in licenses {
        for license_type in &license.types {
            if license_type != "UNKNOWN" && !types.contains(&license_type.as_str()) {
                types.push(license_type);
            }
        }
    }

    if types.is_empty() {
        None
    } else {
        Some(types.join(" AND "))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_get_go_dependencies() {
        let content = r#"require (
            github.com/user/repo v1.0.0
            github.com/another/pkg v2.3.4
        )"#;

        let deps = get_go_dependencies(content);
        assert_eq!(deps.len(), 2);
        assert_eq!(deps[0].name, "github.com/user/repo");
        assert_eq!(deps[0].version, "v1.0.0");
    }

    #[test]
    fn test_get_go_dependencies_single_require() {
        let content = "require github.com/test/pkg v1.0.0";
        let deps = get_go_dependencies(content);
        assert_eq!(deps.len(), 1);
        assert_eq!(deps[0].name, "github.com/test/pkg");
        assert_eq!(deps[0].version, "v1.0.0");
    }

    #[test]
    fn test_get_go_dependencies_with_comments() {
        let content = r#"require (
    github.com/user/repo v1.0.0 // This is a comment
    github.com/another/pkg v2.0.0 # This is also a comment
)"#;

        let deps = get_go_dependencies(content);
        assert_eq!(deps.len(), 2);
        assert_eq!(deps[0].name, "github.com/user/repo");
        assert_eq!(deps[1].name, "github.com/another/pkg");
    }

    #[test]
    fn test_get_go_dependencies_complex_versions() {
        let content = r#"require (
    github.com/user/repo v1.2.3-beta+build
    github.com/another/pkg v2.0.0-rc.1
    github.com/third/mod v0.1.0-alpha
)"#;

        let deps = get_go_dependencies(content);
        assert_eq!(deps.len(), 3);
        assert_eq!(deps[0].version, "v1.2.3-beta+build");
        assert_eq!(deps[1].version, "v2.0.0-rc.1");
        assert_eq!(deps[2].version, "v0.1.0-alpha");
    }

    #[test]
    fn test_get_go_dependencies_empty_content() {
        let content = "";
        let deps = get_go_dependencies(content);
        assert!(deps.is_empty());
    }

    #[test]
    fn test_parse_pkgsite_module_response() {
        let json = r#"{
            "path": "github.com/gorilla/mux",
            "version": "v1.8.1",
            "isLatest": true,
            "isRedistributable": true,
            "licenses": [
                {
                    "types": ["BSD-3-Clause"],
                    "filePath": "LICENSE",
                    "contents": "Copyright (c) 2023 The Gorilla Authors..."
                }
            ]
        }"#;

        let module: PkgsiteModule = serde_json::from_str(json).unwrap();
        assert_eq!(module.licenses.len(), 1);
        assert_eq!(module.licenses[0].types, vec!["BSD-3-Clause"]);
        assert_eq!(module.licenses[0].file_path, "LICENSE");
        assert!(module.licenses[0].contents.starts_with("Copyright"));

        let expression = license_expression_from_pkgsite(&module.licenses);
        assert_eq!(expression, Some("BSD-3-Clause".to_string()));
    }

    #[test]
    fn test_parse_pkgsite_module_response_no_licenses() {
        // The licenses field is absent when not requested or when the module has none
        let json = r#"{"path": "github.com/user/repo", "version": "v1.0.0"}"#;
        let module: PkgsiteModule = serde_json::from_str(json).unwrap();
        assert!(module.licenses.is_empty());
        assert_eq!(license_expression_from_pkgsite(&module.licenses), None);
    }

    #[test]
    fn test_license_expression_from_pkgsite_multiple_types() {
        // e.g. github.com/klauspost/compress: one LICENSE file matching several licenses
        let licenses = vec![PkgsiteLicense {
            types: vec![
                "Apache-2.0".to_string(),
                "BSD-3-Clause".to_string(),
                "MIT".to_string(),
            ],
            file_path: "LICENSE".to_string(),
            contents: String::new(),
        }];

        assert_eq!(
            license_expression_from_pkgsite(&licenses),
            Some("Apache-2.0 AND BSD-3-Clause AND MIT".to_string())
        );
    }

    #[test]
    fn test_license_expression_from_pkgsite_multiple_files_deduplicated() {
        let licenses = vec![
            PkgsiteLicense {
                types: vec!["MIT".to_string()],
                file_path: "LICENSE".to_string(),
                contents: String::new(),
            },
            PkgsiteLicense {
                types: vec!["MIT".to_string(), "Apache-2.0".to_string()],
                file_path: "third_party/LICENSE".to_string(),
                contents: String::new(),
            },
        ];

        assert_eq!(
            license_expression_from_pkgsite(&licenses),
            Some("MIT AND Apache-2.0".to_string())
        );
    }

    #[test]
    fn test_license_expression_from_pkgsite_unknown_filtered() {
        // Non-redistributable modules (e.g. BUSL-licensed) report UNKNOWN with no contents
        let licenses = vec![PkgsiteLicense {
            types: vec!["UNKNOWN".to_string()],
            file_path: "LICENSE".to_string(),
            contents: String::new(),
        }];

        assert_eq!(license_expression_from_pkgsite(&licenses), None);
    }

    #[test]
    fn test_fetch_license_for_go_dependency_error_handling() {
        // Test with invalid package name
        let result = fetch_license_for_go_dependency("invalid/package/name", "v1.0.0", false);
        assert_eq!(result, "Unknown");
    }

    #[test]
    fn test_go_packages_debug() {
        let go_package = GoPackages {
            name: "github.com/test/package".to_string(),
            version: "v1.0.0".to_string(),
        };

        let debug_str = format!("{go_package:?}");
        assert!(debug_str.contains("github.com/test/package"));
        assert!(debug_str.contains("v1.0.0"));
    }

    #[test]
    fn test_parse_go_module_version() {
        // Test with version
        assert_eq!(
            parse_go_module_version("github.com/user/repo@v1.2.3"),
            Some(("github.com/user/repo".to_string(), "v1.2.3".to_string()))
        );

        // Test with complex version
        assert_eq!(
            parse_go_module_version("github.com/user/repo@v1.2.3-0.20210101000000-abcdef123456"),
            Some((
                "github.com/user/repo".to_string(),
                "v1.2.3-0.20210101000000-abcdef123456".to_string()
            ))
        );

        // Test without version
        assert_eq!(
            parse_go_module_version("github.com/user/repo"),
            Some(("github.com/user/repo".to_string(), "unknown".to_string()))
        );
    }

    #[test]
    fn test_parse_go_mod_graph_output() {
        let graph_output = r#"
github.com/myproject@v0.0.0 github.com/gin-gonic/gin@v1.9.1
github.com/myproject@v0.0.0 github.com/golang/protobuf@v1.5.3
github.com/gin-gonic/gin@v1.9.1 github.com/bytedance/sonic@v1.9.1
github.com/gin-gonic/gin@v1.9.1 github.com/chenzhuoyu/base64x@v0.0.0-20221115062448-fe3a3abad311
github.com/bytedance/sonic@v1.9.1 github.com/klauspost/cpuid/v2@v2.0.9
"#;

        let deps = parse_go_mod_graph_output(graph_output, 5);

        // Should include dependencies up to the specified depth
        assert!(!deps.is_empty());

        // Should include root dependencies
        let dep_names: Vec<String> = deps.iter().map(|(name, _)| name.clone()).collect();
        assert!(dep_names.contains(&"github.com/gin-gonic/gin".to_string()));
        assert!(dep_names.contains(&"github.com/golang/protobuf".to_string()));
    }

    #[test]
    fn test_parse_go_mod_graph_output_reports_the_version_go_selects() {
        // The older versions come last, and v0.9.0 sorts after v0.21.0 as text.
        let graph_output = "\
example.org/app golang.org/x/text@v0.21.0
example.org/app github.com/spf13/viper@v1.18.2
example.org/app example.org/pseudo@v0.0.0-20240102000000-aaaaaaaaaaaa
example.org/app example.org/old@v2.0.0+incompatible
github.com/spf13/viper@v1.18.2 golang.org/x/text@v0.14.0
github.com/spf13/viper@v1.18.2 golang.org/x/text@v0.9.0
github.com/spf13/viper@v1.18.2 example.org/pseudo@v0.0.0-20230102000000-ffffffffffff
github.com/spf13/viper@v1.18.2 example.org/old@v1.9.0
";

        let deps = parse_go_mod_graph_output(graph_output, 5);
        let version = |name: &str| {
            deps.iter()
                .find(|(n, _)| n == name)
                .map(|(_, version)| version.as_str())
        };

        assert_eq!(version("golang.org/x/text"), Some("v0.21.0"));
        assert_eq!(
            version("example.org/pseudo"),
            Some("v0.0.0-20240102000000-aaaaaaaaaaaa")
        );
        assert_eq!(version("example.org/old"), Some("v2.0.0+incompatible"));
    }

    #[test]
    fn test_parse_go_mod_graph_output_with_depth_limit() {
        let graph_output = r#"github.com/myproject@v0.0.0 github.com/level1@v1.0.0
github.com/level1@v1.0.0 github.com/level2@v1.0.0
github.com/level2@v1.0.0 github.com/level3@v1.0.0"#;

        // With depth limit 3, should include level1 and level2 but not level3
        let deps = parse_go_mod_graph_output(graph_output, 3);
        let dep_names: Vec<String> = deps.iter().map(|(name, _)| name.clone()).collect();

        // level1 is at depth 1, level2 is at depth 2 - both should be included with max_depth 3
        assert!(dep_names.contains(&"github.com/level1".to_string()));
        assert!(dep_names.contains(&"github.com/level2".to_string()));
        // level3 is at depth 3, should not be included with max_depth 3 (since we check depth >= max_depth)
        assert!(!dep_names.contains(&"github.com/level3".to_string()));
    }

    #[test]
    fn test_parse_go_mod_graph_output_uses_shortest_path() {
        // The longer app -> b -> a path must not prevent discovery via app -> a -> c.
        let graph_output = "\
example.com/app example.com/a@v1.0.0
example.com/app example.com/b@v1.0.0
example.com/a@v1.0.0 example.com/c@v1.0.0
example.com/b@v1.0.0 example.com/a@v1.0.0
example.com/c@v1.0.0 example.com/d@v1.0.0
example.com/d@v1.0.0 example.com/e@v1.0.0
";
        let deps = parse_go_mod_graph_output(graph_output, 3);
        assert_eq!(
            deps,
            ["example.com/a", "example.com/b", "example.com/c"]
                .map(|name| (name.to_string(), "v1.0.0".to_string()))
        );

        // Visiting edges in the opposite order must give the same set and ordering.
        let reversed = graph_output.lines().rev().collect::<Vec<_>>().join("\n");
        assert_eq!(parse_go_mod_graph_output(&reversed, 3), deps);
    }

    #[test]
    fn test_parse_go_mod_graph_output_is_deterministic_across_workspace_roots() {
        // Each workspace member reaches one shared dependency directly and the other
        // through a longer path. Both shortest paths must leave room to visit its child.
        let graph_output = "\
example.com/api example.com/a@v1.0.0
example.com/api example.com/bridge-api@v1.0.0
example.com/worker example.com/b@v1.0.0
example.com/worker example.com/bridge-worker@v1.0.0
example.com/bridge-api@v1.0.0 example.com/b@v1.0.0
example.com/bridge-worker@v1.0.0 example.com/a@v1.0.0
example.com/a@v1.0.0 example.com/child-a@v1.0.0
example.com/b@v1.0.0 example.com/child-b@v1.0.0
example.com/child-a@v1.0.0 example.com/out-of-depth@v1.0.0
";
        let expected = [
            "example.com/a",
            "example.com/b",
            "example.com/bridge-api",
            "example.com/bridge-worker",
            "example.com/child-a",
            "example.com/child-b",
        ]
        .map(|name| (name.to_string(), "v1.0.0".to_string()));
        let reversed = graph_output.lines().rev().collect::<Vec<_>>().join("\n");
        for graph in [graph_output, reversed.as_str()] {
            for _ in 0..8 {
                assert_eq!(parse_go_mod_graph_output(graph, 3), expected);
            }
        }
    }

    #[test]
    fn test_parse_go_mod_graph_output_leaves_out_the_scanned_module() {
        let graph_output = "\
example.org/app github.com/spf13/pflag@v1.0.5
example.org/app github.com/spf13/cobra@v1.8.0
github.com/spf13/cobra@v1.8.0 github.com/spf13/pflag@v1.0.5
";

        let deps = parse_go_mod_graph_output(graph_output, 5);
        let names: Vec<&str> = deps.iter().map(|(name, _)| name.as_str()).collect();
        assert_eq!(names, ["github.com/spf13/cobra", "github.com/spf13/pflag"]);
    }

    #[test]
    fn test_resolve_go_dependencies_fallback() {
        let direct_deps = vec![
            GoPackages {
                name: "github.com/test/pkg1".to_string(),
                version: "v1.0.0".to_string(),
            },
            GoPackages {
                name: "github.com/test/pkg2".to_string(),
                version: "v2.0.0".to_string(),
            },
        ];

        // This should fall back to direct dependencies when go mod graph fails
        let result = resolve_go_dependencies("/nonexistent/go.mod", &direct_deps, 5);

        assert_eq!(result.len(), 2);
        assert_eq!(
            result[0],
            ("github.com/test/pkg1".to_string(), "v1.0.0".to_string())
        );
        assert_eq!(
            result[1],
            ("github.com/test/pkg2".to_string(), "v2.0.0".to_string())
        );
    }

    #[test]
    fn test_is_excluded_go_module() {
        // Test that standard Go modules are excluded
        assert!(is_excluded_go_module("go"));
        assert!(is_excluded_go_module("toolchain"));

        // Test that regular packages are not excluded
        assert!(!is_excluded_go_module("github.com/user/repo"));
        assert!(!is_excluded_go_module("go.uber.org/zap"));
    }

    #[test]
    fn test_get_go_dependencies_excludes_toolchain() {
        let content = r#"require (
            github.com/gin-gonic/gin v1.9.1
            go v1.21
            github.com/spf13/cobra v1.8.0
            toolchain go1.24
        )"#;

        let deps = get_go_dependencies(content);
        // Should only have 2 real dependencies, go and toolchain should be filtered out
        assert_eq!(deps.len(), 2);
        assert_eq!(deps[0].name, "github.com/gin-gonic/gin");
        assert_eq!(deps[1].name, "github.com/spf13/cobra");
    }

    #[test]
    fn test_parse_go_module_version_excludes_toolchain() {
        // Test that go module is filtered out
        assert!(parse_go_module_version("go@1.21").is_none());

        // Test that toolchain module is filtered out
        assert!(parse_go_module_version("toolchain@go1.24").is_none());

        // Test that regular modules are parsed correctly
        let result = parse_go_module_version("github.com/user/repo@v1.2.3");
        assert!(result.is_some());
        let (name, version) = result.unwrap();
        assert_eq!(name, "github.com/user/repo");
        assert_eq!(version, "v1.2.3");
    }

    #[test]
    fn test_parse_go_work_use_directives_block() {
        let content = r#"go 1.22

use (
    ./api
    ./worker
    ./shared
)
"#;
        let dirs = parse_go_work_use_directives(content);
        assert_eq!(dirs, vec!["./api", "./worker", "./shared"]);
    }

    #[test]
    fn test_parse_go_work_use_directives_single() {
        let content = "go 1.22\n\nuse ./only\n";
        let dirs = parse_go_work_use_directives(content);
        assert_eq!(dirs, vec!["./only"]);
    }

    #[test]
    fn test_parse_go_work_use_directives_with_comments() {
        let content = r#"go 1.22

use (
    ./api      // public api
    ./worker   // background worker
)
"#;
        let dirs = parse_go_work_use_directives(content);
        assert_eq!(dirs, vec!["./api", "./worker"]);
    }

    #[test]
    fn test_parse_go_work_use_directives_empty() {
        assert!(parse_go_work_use_directives("go 1.22\n").is_empty());
    }

    #[test]
    fn test_read_go_module_name() {
        let temp = tempfile::TempDir::new().unwrap();
        let path = temp.path().join("go.mod");
        std::fs::write(&path, "module github.com/example/svc\n\ngo 1.22\n").unwrap();
        assert_eq!(
            read_go_module_name(&path),
            Some("github.com/example/svc".to_string())
        );
    }

    #[test]
    fn test_workspace_ignores_module_comments_and_replacements_of_members() {
        for replacement in [
            "replace example.com/lib => example.com/fork v1.0.0",
            "replace example.com/lib v1.2.3 => example.com/fork v1.0.0",
        ] {
            let temp = tempfile::TempDir::new().unwrap();
            let root = temp.path();
            for dir in ["app", "lib"] {
                fs::create_dir_all(root.join(dir)).unwrap();
            }
            fs::write(
                root.join("go.work"),
                "go 1.21\n\nuse (\n\t./app\n\t./lib\n)\n",
            )
            .unwrap();
            fs::write(
                root.join("app/go.mod"),
                format!(
                    "module \"example.com/app\" // application\n\ngo 1.21\n\nrequire (\n\texample.com/lib v1.2.3\n\texample.com/ext v1.0.0\n)\n\n{replacement}\nreplace example.com/ext => example.com/ext-fork v1.1.0\n"
                ),
            )
            .unwrap();
            fs::write(
                root.join("lib/go.mod"),
                "module example.com/lib // the library\n\ngo 1.21\n\nrequire example.com/shared v1.0.0\n",
            )
            .unwrap();

            assert_eq!(
                read_go_module_name(&root.join("app/go.mod")),
                Some("example.com/app".to_string())
            );
            assert_eq!(
                read_go_module_name(&root.join("lib/go.mod")),
                Some("example.com/lib".to_string())
            );

            let cfg = crate::config::FeludaConfig::default();
            let members_of = resolve_go_workspace_dependencies(root, &cfg);
            let expected = BTreeMap::from([
                (
                    ("example.com/ext-fork".to_string(), "v1.1.0".to_string()),
                    BTreeSet::from(["example.com/app".to_string()]),
                ),
                (
                    ("example.com/shared".to_string(), "v1.0.0".to_string()),
                    BTreeSet::from(["example.com/lib".to_string()]),
                ),
            ]);
            assert_eq!(members_of, expected, "{replacement}");
        }
    }

    #[test]
    fn test_workspace_members_are_not_reported_as_dependencies() {
        for version in ["v0.0.0", "v1.2.3"] {
            let temp = tempfile::TempDir::new().unwrap();
            let root = temp.path();
            for dir in ["app", "lib", "tools"] {
                fs::create_dir_all(root.join(dir)).unwrap();
            }
            fs::write(
                root.join("go.work"),
                "go 1.21\n\nuse (\n\t./app\n\t./lib\n\t./tools\n)\n",
            )
            .unwrap();
            fs::write(
                root.join("app/go.mod"),
                format!(
                    "module example.com/app\n\ngo 1.21\n\nrequire (\n\texample.com/lib {version}\n\texample.com/lib/external v1.0.0\n\texample.com/shared v1.0.0\n)\n\nreplace example.com/lib => ../lib\n"
                ),
            )
            .unwrap();
            fs::write(
                root.join("lib/go.mod"),
                "module example.com/lib\n\ngo 1.21\n\nrequire (\n\tgithub.com/pkg/errors v0.9.1\n\texample.com/shared v1.0.0\n)\n",
            )
            .unwrap();
            fs::write(
                root.join("tools/go.mod"),
                "module example.com/tools\n\ngo 1.21\n\nrequire (\n\texample.com/app v0.0.0\n\texample.com/alias v1.0.0\n\texample.com/tools v1.0.0\n)\n\nreplace example.com/alias => example.com/lib v1.2.3\n",
            )
            .unwrap();

            let cfg = crate::config::FeludaConfig::default();
            let members_of = resolve_go_workspace_dependencies(root, &cfg);
            let expected = BTreeMap::from([
                (
                    ("example.com/lib/external".to_string(), "v1.0.0".to_string()),
                    BTreeSet::from(["example.com/app".to_string()]),
                ),
                (
                    ("example.com/shared".to_string(), "v1.0.0".to_string()),
                    BTreeSet::from(["example.com/app".to_string(), "example.com/lib".to_string()]),
                ),
                (
                    ("github.com/pkg/errors".to_string(), "v0.9.1".to_string()),
                    BTreeSet::from(["example.com/lib".to_string()]),
                ),
            ]);
            assert_eq!(members_of, expected, "member version {version}");
        }
    }

    #[test]
    fn test_analyze_go_workspace_licenses_empty_workspace() {
        let temp = tempfile::TempDir::new().unwrap();
        std::fs::write(temp.path().join("go.work"), "go 1.22\n").unwrap();
        let cfg = crate::config::FeludaConfig::default();
        let result = analyze_go_workspace_licenses(temp.path(), &cfg, false);
        assert!(result.is_empty());
    }

    #[test]
    fn test_parse_and_apply_go_replaces() {
        let content = r#"
module example.com/app

go 1.21

require (
    github.com/pkg/errors v0.9.1
    golang.org/x/tools v0.53.0
    example.com/pinned v1.0.0
    example.com/local v0.1.0
)

replace github.com/pkg/errors => github.com/juju/errors v1.0.0

replace (
    golang.org/x/tools => golang.org/x/tools v0.35.0 // downgrade
    example.com/pinned v1.0.0 => example.com/fork v2.0.0
    example.com/local => ./local/pkg
)
"#;
        let replaces = parse_go_replaces(content);
        assert_eq!(replaces.len(), 4);

        let deps = vec![
            ("github.com/pkg/errors".into(), "v0.9.1".into()),
            ("golang.org/x/tools".into(), "v0.53.0".into()),
            ("example.com/pinned".into(), "v1.0.0".into()),
            ("example.com/pinned".into(), "v1.1.0".into()),
            ("example.com/local".into(), "v0.1.0".into()),
        ];

        let applied = apply_go_replaces(deps, &replaces, &[]);
        assert_eq!(
            applied,
            vec![
                ("github.com/juju/errors".to_string(), "v1.0.0".to_string()),
                ("golang.org/x/tools".to_string(), "v0.35.0".to_string()),
                ("example.com/fork".to_string(), "v2.0.0".to_string()),
                ("example.com/pinned".to_string(), "v1.1.0".to_string()),
                ("example.com/local".to_string(), "v0.1.0".to_string()),
            ]
        );
    }

    #[test]
    fn test_go_work_replace_overrides_versioned_go_mod_replace() {
        let member_mod = r#"
module example.com/svc

go 1.21

require github.com/pkg/errors v0.9.1

replace github.com/pkg/errors v0.9.1 => github.com/pkg/errors v0.8.0
"#;
        let go_work = r#"
go 1.21

use ./svc

replace (
    github.com/pkg/errors => github.com/juju/errors v1.0.0
)
"#;
        let mod_replaces = parse_go_replaces(member_mod);
        let work_replaces = parse_go_replaces(go_work);

        let applied = apply_go_replaces(
            vec![("github.com/pkg/errors".into(), "v0.9.1".into())],
            &mod_replaces,
            &work_replaces,
        );
        assert_eq!(
            applied,
            vec![("github.com/juju/errors".to_string(), "v1.0.0".to_string())]
        );
    }

    #[test]
    fn test_workspace_member_replace_applies_to_all_members() {
        let temp = tempfile::TempDir::new().unwrap();
        let dir_a = temp.path().join("a");
        let dir_b = temp.path().join("b");
        std::fs::create_dir_all(&dir_a).unwrap();
        std::fs::create_dir_all(&dir_b).unwrap();

        std::fs::write(
            temp.path().join("go.work"),
            "go 1.21\n\nuse (\n\t./a\n\t./b\n)\n",
        )
        .unwrap();
        std::fs::write(
            dir_a.join("go.mod"),
            r#"module example.invalid/a

go 1.21

require example.invalid/orig v0.9.1

replace example.invalid/orig => example.invalid/fork v1.0.0
"#,
        )
        .unwrap();
        std::fs::write(
            dir_b.join("go.mod"),
            r#"module example.invalid/b

go 1.21

require example.invalid/orig v0.9.1
"#,
        )
        .unwrap();

        let cfg = crate::config::FeludaConfig::default();
        let members_of = resolve_go_workspace_dependencies(temp.path(), &cfg);

        assert!(
            !members_of.contains_key(&("example.invalid/orig".to_string(), "v0.9.1".to_string()))
        );
        let members = members_of
            .get(&("example.invalid/fork".to_string(), "v1.0.0".to_string()))
            .expect("replacement should be present across workspace");
        assert_eq!(
            members,
            &BTreeSet::from([
                "example.invalid/a".to_string(),
                "example.invalid/b".to_string(),
            ])
        );
    }

    #[test]
    fn test_workspace_go_work_replace_beats_versioned_member_replace() {
        let temp = tempfile::TempDir::new().unwrap();
        let dir_a = temp.path().join("a");
        std::fs::create_dir_all(&dir_a).unwrap();

        std::fs::write(
            temp.path().join("go.work"),
            r#"go 1.21

use ./a

replace example.invalid/orig => example.invalid/work-fork v1.0.0
"#,
        )
        .unwrap();
        std::fs::write(
            dir_a.join("go.mod"),
            r#"module example.invalid/a

go 1.21

require example.invalid/orig v0.9.1

replace example.invalid/orig v0.9.1 => example.invalid/orig v0.8.0
"#,
        )
        .unwrap();

        let cfg = crate::config::FeludaConfig::default();
        let members_of = resolve_go_workspace_dependencies(temp.path(), &cfg);

        assert!(
            !members_of.contains_key(&("example.invalid/orig".to_string(), "v0.8.0".to_string()))
        );
        let members = members_of
            .get(&(
                "example.invalid/work-fork".to_string(),
                "v1.0.0".to_string(),
            ))
            .expect("go.work replace should win over versioned go.mod replace");
        assert_eq!(members, &BTreeSet::from(["example.invalid/a".to_string()]));
    }

    #[test]
    fn test_resolve_go_mod_dependencies_applies_replace_without_go_graph() {
        let temp = tempfile::TempDir::new().unwrap();
        let go_mod = temp.path().join("go.mod");
        std::fs::write(
            &go_mod,
            r#"module example.invalid/app

go 1.21

require example.invalid/orig v0.9.1

replace example.invalid/orig => example.invalid/fork v1.0.0
"#,
        )
        .unwrap();

        let cfg = crate::config::FeludaConfig::default();
        let deps = resolve_go_mod_dependencies(go_mod.to_str().unwrap(), &cfg);
        assert_eq!(
            deps,
            vec![("example.invalid/fork".to_string(), "v1.0.0".to_string())]
        );
    }

    #[test]
    fn test_apply_go_replaces_on_go_mod_graph_output() {
        let graph_output = "example.com/app github.com/pkg/errors@v0.9.1\n";
        let replaces =
            parse_go_replaces("replace github.com/pkg/errors => github.com/juju/errors v1.0.0\n");
        let deps = apply_go_replaces(parse_go_mod_graph_output(graph_output, 5), &replaces, &[]);
        assert_eq!(
            deps,
            vec![("github.com/juju/errors".to_string(), "v1.0.0".to_string())]
        );
    }
}
