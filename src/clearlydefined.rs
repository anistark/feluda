//! ClearlyDefined as a last-resort license source.
//!
//! Every resolution path feluda has ends somewhere. A manifest may state no license, a registry
//! may not carry one, an installed wheel may ship no metadata, and the GitHub fallback only helps
//! when the analyzer knows which repository to ask about. Those findings report as Unknown, which
//! in a compliance report is the least useful answer available.
//!
//! [ClearlyDefined](https://clearlydefined.io) curates exactly this gap: one definition per package
//! coordinate, harvested by scancode, licensee and reuse, then corrected by human curation. It is
//! free, unauthenticated, and has a batch endpoint, so a whole scan's unknowns cost one request.
//!
//! This runs as a pass over finished findings rather than inside the analyzers. All three scan
//! sources produce `Vec<LicenseInfo>` carrying an ecosystem, a name and a version, which is the
//! coordinate ClearlyDefined keys on, so one pass covers manifests, ingested SBOMs and cataloged
//! filesystems alike and nothing has to be threaded through eight language modules.
//!
//! Only `licensed.declared` is read. The same document carries per-file scan results under
//! `facets.core.discovered`, but those include the licenses of test fixtures and vendored code
//! inside the package, and reporting one of those as the package's license would be worse than
//! reporting Unknown.
//!
//! A build with no network answers from a file of definitions instead, and `--update-definitions`
//! is how that file gets written: a connected run records what it resolved, the file is committed,
//! and the air gapped run reads it back.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::time::Duration;

use serde::Deserialize;
use serde_json::Value;

use crate::cache;
use crate::cli::with_spinner;
use crate::config;
use crate::debug::{log, FeludaError, FeludaResult, LogLevel};
use crate::licenses::{
    fetch_licenses_from_github, get_osi_status, is_license_restrictive, is_unresolved_license,
    LicenseInfo,
};
use crate::purl::Ecosystem;

/// Trims the per-file scan results out of the response. They are not read, and they are the bulk
/// of a definition: a batch of eight packages is 190KB with them and 12KB without.
const NO_FILES: &str = "?expand=-files";

/// Coordinates per request. The service accepts far more, but a bounded batch keeps one slow
/// response from stalling a whole scan and keeps the retry cost small when one fails.
const BATCH_SIZE: usize = 100;

/// A successful batch answers in a second or two. The service does occasionally accept a request
/// and never answer it, though, so the timeout is what bounds the cost of that rather than what
/// a slow answer needs.
const REQUEST_TIMEOUT: Duration = Duration::from_secs(10);

/// Attempts per batch, and the pause between them. The failure this retries is that silent hang,
/// which a second attempt on a fresh connection usually does not hit. A 429 or 503 is not retried
/// here: `http_stats::send` has already asked again on those.
const ATTEMPTS: usize = 2;
const RETRY_BACKOFF: Duration = Duration::from_secs(1);

/// Values `licensed.declared` uses to say it has no answer.
const NO_ANSWER: &[&str] = &["NOASSERTION", "NONE", "OTHER", "UNKNOWN"];

/// What an entry recorded for a coordinate the service had no answer for says. It reads back as no
/// answer, and it marks the coordinate as one a person can fill in by hand.
const PLACEHOLDER: &str = "NOASSERTION";

static DISABLED: OnceLock<bool> = OnceLock::new();
static UPDATE_DEFINITIONS: OnceLock<bool> = OnceLock::new();

/// Turn the lookup off for this process, from `--no-clearlydefined`.
pub fn set_disabled(disabled: bool) {
    let _ = DISABLED.set(disabled);
}

/// Record what this process resolves into the definitions file, from `--update-definitions`.
///
/// Fails when there is nothing to record into: the lookup is turned off in configuration, or no
/// definitions file is configured. Either way the flag would otherwise do nothing, silently.
pub fn set_update_definitions(update: bool) -> FeludaResult<()> {
    if update {
        let settings = config::load_config()?.clearlydefined;
        if !settings.enabled {
            return Err(usage_error(
                "--update-definitions needs ClearlyDefined, which [clearlydefined] enabled = false turns off",
            ));
        }
        if definitions_path(settings.definitions.as_deref()).is_none() {
            return Err(usage_error(
                "--update-definitions needs a file to write: set [clearlydefined] definitions in \
                 .feluda.toml or FELUDA_CLEARLYDEFINED_DEFINITIONS",
            ));
        }
    }
    let _ = UPDATE_DEFINITIONS.set(update);
    Ok(())
}

/// Where definitions come from on this run.
enum Source {
    /// The batch endpoint, with the answer cache in front of it.
    Service(String),
    /// A file of definitions standing in for the service, for a build with no network. Nothing is
    /// asked over the network and the cache is not consulted: the file is the whole answer.
    File(PathBuf),
    /// The file first and the service for whatever it does not answer, with what the run knows
    /// written back to the file afterwards. The connected half of the air gapped workflow.
    Update { endpoint: String, path: PathBuf },
}

/// Say what was wrong on stderr as well as returning it, since `FeludaError::log` only prints under
/// `--debug` and a bare exit code does not explain a flag that cannot be honoured.
fn usage_error(message: &str) -> FeludaError {
    eprintln!("❌ {message}");
    FeludaError::Config(message.to_string())
}

fn definitions_path(configured: Option<&str>) -> Option<PathBuf> {
    configured
        .map(str::trim)
        .filter(|path| !path.is_empty())
        .map(PathBuf::from)
}

/// The source to ask, or `None` when this run must not ask at all.
fn source() -> Option<Source> {
    if *DISABLED.get().unwrap_or(&false) {
        log(LogLevel::Info, "ClearlyDefined disabled by flag");
        return None;
    }
    let settings = config::load_config().ok()?.clearlydefined;
    if !settings.enabled {
        log(LogLevel::Info, "ClearlyDefined disabled by configuration");
        return None;
    }
    let endpoint = format!("{}{NO_FILES}", settings.endpoint);
    let updating = *UPDATE_DEFINITIONS.get().unwrap_or(&false);
    Some(match definitions_path(settings.definitions.as_deref()) {
        Some(path) if updating => Source::Update { endpoint, path },
        Some(path) => Source::File(path),
        None => Source::Service(endpoint),
    })
}

/// Fill in licenses ClearlyDefined knows and feluda could not resolve.
///
/// Findings that already carry a license are untouched, and so are the ones whose ecosystem has no
/// ClearlyDefined coordinate. A finding this does resolve is reclassified, since its restrictiveness
/// and OSI status were decided against the Unknown it used to hold.
///
/// Returns the indices it filled in, which is what an ingested SBOM needs in order to write those
/// licenses back into the enriched copy.
///
/// Never fails: a network error, a bad response or a coordinate the service has never seen all
/// leave the finding exactly where it already was.
pub fn resolve_unknown_licenses(findings: &mut [LicenseInfo], strict: bool) -> Vec<usize> {
    let Some(source) = source() else {
        return Vec::new();
    };

    let pending: Vec<(usize, String)> = findings
        .iter()
        .enumerate()
        .filter(|(_, info)| is_unresolved_license(info.license.as_deref()))
        .filter_map(|(index, info)| Some((index, coordinates(info)?)))
        .collect();

    // Asked even when nothing is pending while updating, so the file still gets what the other
    // tiers resolved.
    let answers = if pending.is_empty() {
        HashMap::new()
    } else {
        log(
            LogLevel::Info,
            &format!(
                "Asking ClearlyDefined about {} unresolved package(s)",
                pending.len()
            ),
        );
        with_spinner("🔍: ClearlyDefined", |indicator| {
            let answers = match &source {
                Source::Service(endpoint) => lookup(&pending, endpoint),
                Source::File(path) => lookup_in_file(&pending, path),
                Source::Update { endpoint, path } => lookup_for_update(&pending, path, endpoint),
            };
            let resolved = answers.values().filter(|license| license.is_some()).count();
            indicator.update_progress(&format!("{resolved} resolved"));
            answers
        })
    };

    let resolved = apply_answers(findings, &pending, &answers, strict);

    if let Source::Update { path, .. } = &source {
        record_definitions(path, findings, &answers);
    }

    resolved
}

/// Write each answer into its finding and reclassify it. Returns the indices it filled in.
fn apply_answers(
    findings: &mut [LicenseInfo],
    pending: &[(usize, String)],
    answers: &HashMap<String, Option<String>>,
    strict: bool,
) -> Vec<usize> {
    if !answers.values().any(Option::is_some) {
        return Vec::new();
    }

    let mut resolved = Vec::new();
    let known_licenses = fetch_licenses_from_github().unwrap_or_default();
    for (index, coordinate) in pending {
        let Some(Some(license)) = answers.get(coordinate) else {
            continue;
        };
        let info = &mut findings[*index];
        log(
            LogLevel::Info,
            &format!("ClearlyDefined resolved {coordinate} as {license}"),
        );
        info.license = Some(license.clone());
        info.is_restrictive = is_license_restrictive(&info.license, &known_licenses, strict);
        info.osi_status = get_osi_status(license);
        resolved.push(*index);
    }

    resolved
}

/// Answer every coordinate, from the cache where possible and the API for the rest.
///
/// Misses are cached as well as hits: a package ClearlyDefined has never heard of should not cost
/// a request on every subsequent run.
fn lookup(pending: &[(usize, String)], endpoint: &str) -> HashMap<String, Option<String>> {
    let cached = cache::load_clearlydefined_from_cache()
        .unwrap_or_default()
        .unwrap_or_default();

    let mut answers: HashMap<String, Option<String>> = HashMap::new();
    let mut missing: HashSet<String> = HashSet::new();
    for (_, coordinate) in pending {
        match cached.get(coordinate) {
            Some(license) => {
                answers.insert(coordinate.clone(), license.clone());
            }
            None => {
                missing.insert(coordinate.clone());
            }
        }
    }
    let missing: Vec<String> = missing.into_iter().collect();

    if missing.is_empty() {
        return answers;
    }

    let mut fetched = 0;
    for batch in missing.chunks(BATCH_SIZE) {
        let Some(definitions) = fetch_batch(batch, endpoint) else {
            // Stop rather than work through the remaining batches: whatever is wrong with the
            // service or the network is not specific to this batch, and this is a fallback that
            // must not turn a scan into a wait.
            log(
                LogLevel::Warn,
                "Giving up on ClearlyDefined for this run; unresolved licenses stay unresolved",
            );
            break;
        };
        fetched += batch.len();
        for coordinate in batch {
            let license = definitions.get(coordinate).and_then(declared_license);
            answers.insert(coordinate.clone(), license);
        }
    }

    if fetched > 0 {
        let mut to_cache = cached;
        to_cache.extend(answers.clone());
        if let Err(e) = cache::save_clearlydefined_to_cache(&to_cache) {
            log(
                LogLevel::Warn,
                &format!("Failed to save ClearlyDefined cache: {e}"),
            );
        }
    }

    answers
}

/// Answer every coordinate from a file of definitions.
///
/// A file that cannot be read or parsed answers nothing, and says so on stderr rather than only in
/// the debug log: a project that configured a file did so because the network is not an option,
/// so quietly resolving nothing would look exactly like the service being down.
fn lookup_in_file(pending: &[(usize, String)], path: &Path) -> HashMap<String, Option<String>> {
    let definitions = match read_definitions_file(path) {
        Ok(definitions) => definitions,
        Err(e) => {
            eprintln!(
                "⚠️  ClearlyDefined definitions file {} could not be used: {e}",
                path.display()
            );
            return HashMap::new();
        }
    };
    log(
        LogLevel::Info,
        &format!(
            "Answering from {} definition(s) in {}",
            definitions.len(),
            path.display()
        ),
    );

    pending
        .iter()
        .map(|(_, coordinate)| {
            let license = definitions
                .get(coordinate)
                .and_then(Entry::declared_license);
            (coordinate.clone(), license)
        })
        .collect()
}

fn read_definitions_file(path: &Path) -> Result<HashMap<String, Entry>, String> {
    let contents = std::fs::read_to_string(path).map_err(|e| e.to_string())?;
    serde_json::from_str(&contents).map_err(|e| e.to_string())
}

/// Answer from the file what it can, and ask the service about the rest.
///
/// The file may not exist yet, since the first update is what creates it. One that exists and
/// cannot be read is left to `record_definitions` to report, which also refuses to overwrite it.
fn lookup_for_update(
    pending: &[(usize, String)],
    path: &Path,
    endpoint: &str,
) -> HashMap<String, Option<String>> {
    let recorded = read_definitions_file(path).unwrap_or_default();

    let mut answers = HashMap::new();
    let mut unanswered = Vec::new();
    for (index, coordinate) in pending {
        match recorded.get(coordinate).and_then(Entry::declared_license) {
            Some(license) => {
                answers.insert(coordinate.clone(), Some(license));
            }
            None => unanswered.push((*index, coordinate.clone())),
        }
    }

    if !unanswered.is_empty() {
        answers.extend(lookup(&unanswered, endpoint));
    }
    answers
}

/// Merge what this run knows into the definitions file.
///
/// Every finding with a coordinate is recorded, not only the ones ClearlyDefined answered. A run
/// with no network loses the registries as well as ClearlyDefined, so a dependency a registry
/// resolved here would be unresolved there, and the file is the only thing it can fall back on.
/// A coordinate the service had no answer for is recorded as a placeholder for a person to fill in;
/// one whose batch never got an answer at all is left out, since nothing was learned about it.
fn record_definitions(
    path: &Path,
    findings: &[LicenseInfo],
    answers: &HashMap<String, Option<String>>,
) {
    let mut recorded: BTreeMap<String, Value> = if path.exists() {
        let parsed = std::fs::read_to_string(path)
            .map_err(|e| e.to_string())
            .and_then(|contents| serde_json::from_str(&contents).map_err(|e| e.to_string()));
        match parsed {
            Ok(recorded) => recorded,
            Err(e) => {
                eprintln!(
                    "⚠️  ClearlyDefined definitions file {} was not updated: {e}",
                    path.display()
                );
                return;
            }
        }
    } else {
        BTreeMap::new()
    };

    let observed = findings.iter().filter_map(|info| {
        let coordinate = coordinates(info)?;
        let license = info
            .license
            .as_deref()
            .filter(|license| !is_unresolved_license(Some(license)))
            .and_then(usable_license);
        if license.is_none() && !answers.contains_key(&coordinate) {
            return None;
        }
        Some((coordinate, license))
    });

    let changed = merge_definitions(&mut recorded, observed);
    if changed == 0 {
        log(
            LogLevel::Info,
            &format!("{} already holds every definition", path.display()),
        );
        return;
    }

    let written = serde_json::to_string_pretty(&recorded)
        .map_err(|e| e.to_string())
        .and_then(|json| std::fs::write(path, json + "\n").map_err(|e| e.to_string()));
    match written {
        Ok(()) => eprintln!(
            "✓ ClearlyDefined definitions written to {} ({changed} {})",
            path.display(),
            if changed == 1 { "entry" } else { "entries" }
        ),
        Err(e) => eprintln!(
            "⚠️  ClearlyDefined definitions file {} could not be written: {e}",
            path.display()
        ),
    }
}

/// Fold observed licenses into the recorded entries. Returns how many entries it added or changed.
///
/// An entry that already names a license is never replaced: it is either an earlier answer or a
/// correction someone made on purpose, and the file is theirs. Only a missing entry or one that
/// answers nothing (a placeholder, an undeclared definition) gives way to a license.
fn merge_definitions(
    recorded: &mut BTreeMap<String, Value>,
    observed: impl IntoIterator<Item = (String, Option<String>)>,
) -> usize {
    let mut changed = 0;
    for (coordinate, license) in observed {
        let answers = recorded
            .get(&coordinate)
            .map(|entry| entry_license(entry).is_some());
        let replace = match answers {
            None => true,
            Some(false) => license.is_some(),
            Some(true) => false,
        };
        if replace {
            let value = license.unwrap_or_else(|| PLACEHOLDER.to_string());
            recorded.insert(coordinate, Value::String(value));
            changed += 1;
        }
    }
    changed
}

fn entry_license(entry: &Value) -> Option<String> {
    Entry::deserialize(entry).ok()?.declared_license()
}

/// One value in a definitions file: what the service returns for the coordinate, or just the
/// declared license. The first is what a `curl` against the batch endpoint produces, the second is
/// what a person writes by hand.
#[derive(Debug, Deserialize)]
#[serde(untagged)]
enum Entry {
    Declared(String),
    Definition(Definition),
}

impl Entry {
    fn declared_license(&self) -> Option<String> {
        match self {
            Entry::Declared(declared) => usable_license(declared),
            Entry::Definition(definition) => declared_license(definition),
        }
    }
}

/// One batch, retried once on a fresh connection.
///
/// The service intermittently accepts a request and never answers it, and a pooled connection it
/// has done that on tends to do it again, so each attempt gets its own client rather than sharing
/// one across the batch.
fn fetch_batch(batch: &[String], endpoint: &str) -> Option<HashMap<String, Definition>> {
    for attempt in 0..ATTEMPTS {
        if attempt > 0 {
            std::thread::sleep(RETRY_BACKOFF);
        }
        match fetch_batch_once(batch, endpoint) {
            Ok(definitions) => return Some(definitions),
            Err(Miss::Busy) => return None,
            Err(Miss::Failed) => {}
        }
    }
    None
}

/// Why an attempt brought back no definitions.
enum Miss {
    /// Still answering 429 or 503 after `http_stats` retried, which another attempt would repeat.
    Busy,
    /// No answer, an error status, or a body that did not parse.
    Failed,
}

fn fetch_batch_once(batch: &[String], endpoint: &str) -> Result<HashMap<String, Definition>, Miss> {
    // HTTP/1.1 by negotiation, not by preference: the service accepts an HTTP/2 POST and then
    // never answers it at all.
    let client = crate::http_stats::client_builder()
        .user_agent(concat!("feluda/", env!("CARGO_PKG_VERSION")))
        .timeout(REQUEST_TIMEOUT)
        .http1_only()
        .build()
        .inspect_err(|e| {
            log(
                LogLevel::Warn,
                &format!("Could not build ClearlyDefined client: {e}"),
            )
        })
        .map_err(|_| Miss::Failed)?;

    let response = crate::http_stats::send(endpoint, || client.post(endpoint).json(&batch).send())
        .inspect_err(|e| {
            log(
                LogLevel::Warn,
                &format!("ClearlyDefined request failed: {e}"),
            )
        })
        .map_err(|_| Miss::Failed)?;

    if !response.status().is_success() {
        log(
            LogLevel::Warn,
            &format!("ClearlyDefined returned {}", response.status()),
        );
        return Err(if crate::http_stats::is_busy(response.status()) {
            Miss::Busy
        } else {
            Miss::Failed
        });
    }

    response
        .json::<HashMap<String, Definition>>()
        .inspect_err(|e| {
            log(
                LogLevel::Warn,
                &format!("Could not read ClearlyDefined response: {e}"),
            )
        })
        .map_err(|_| Miss::Failed)
}

#[derive(Debug, Deserialize)]
struct Definition {
    #[serde(default)]
    licensed: Option<Licensed>,
}

#[derive(Debug, Deserialize)]
struct Licensed {
    #[serde(default)]
    declared: Option<String>,
}

/// The declared license of a definition, or `None` when it declares nothing usable.
fn declared_license(definition: &Definition) -> Option<String> {
    usable_license(definition.licensed.as_ref()?.declared.as_ref()?)
}

/// A declared value as a license, or `None` when it is one of the ways of saying there is none.
fn usable_license(declared: &str) -> Option<String> {
    let declared = declared.trim();
    if declared.is_empty() || NO_ANSWER.contains(&declared.to_ascii_uppercase().as_str()) {
        return None;
    }
    Some(declared.to_string())
}

/// The ClearlyDefined coordinate for a finding: `type/provider/namespace/name/revision`.
///
/// `None` for anything the service does not index or cannot usefully answer. rpm and apk are not
/// harvested at all. Debian is harvested (`deb/debian/-/<name>/<version>_<arch>`, epoch dropped)
/// but almost never with a declared license: on `debian:12-slim` it declared one for 10 of 88
/// packages, half of those partly `NOASSERTION`, and none of the ones the copyright files leave
/// unresolved. Its per-file `discovered` licenses are not a conclusion. CRAN and Conan are not
/// supported; and a `generic` finding is a path, not a package.
fn coordinates(info: &LicenseInfo) -> Option<String> {
    let (kind, provider) = match info.ecosystem {
        Ecosystem::Cargo => ("crate", "cratesio"),
        Ecosystem::Npm => ("npm", "npmjs"),
        Ecosystem::Pypi => ("pypi", "pypi"),
        Ecosystem::Maven => ("maven", "mavencentral"),
        Ecosystem::Gem => ("gem", "rubygems"),
        Ecosystem::Nuget => ("nuget", "nuget"),
        Ecosystem::Golang => ("go", "golang"),
        Ecosystem::Cran
        | Ecosystem::Conan
        | Ecosystem::Julia
        | Ecosystem::Deb
        | Ecosystem::Rpm
        | Ecosystem::Apk
        | Ecosystem::Generic => return None,
    };

    let (namespace, name) = split_name(info.ecosystem, info.name.trim())?;
    let revision = revision(info.ecosystem, info.version.trim())?;
    Some(format!("{kind}/{provider}/{namespace}/{name}/{revision}"))
}

/// Split a display name into ClearlyDefined's namespace and name, `-` when there is no namespace.
fn split_name(ecosystem: Ecosystem, name: &str) -> Option<(String, String)> {
    if name.is_empty() {
        return None;
    }
    // Maven's namespace is the group id, and an artifact reported without one cannot be located:
    // asking with an empty namespace would be asking about a different package.
    if ecosystem == Ecosystem::Maven && !name.contains(':') {
        return None;
    }

    let split = match ecosystem {
        // An npm scope is the namespace and keeps its `@`.
        Ecosystem::Npm => name
            .strip_prefix('@')
            .and_then(|rest| rest.split_once('/'))
            .map(|(scope, package)| (format!("@{scope}"), package.to_string())),
        Ecosystem::Maven => name
            .split_once(':')
            .map(|(group, artifact)| (group.to_string(), artifact.to_string())),
        // A Go module path is a namespace of path segments plus a final name, and the separators
        // inside the namespace are escaped so the coordinate keeps its five parts.
        Ecosystem::Golang => name
            .rsplit_once('/')
            .map(|(namespace, package)| (namespace.replace('/', "%2f"), package.to_string())),
        _ => None,
    };

    let (namespace, name) = split.unwrap_or_else(|| ("-".to_string(), name.to_string()));
    if name.is_empty() || namespace.is_empty() {
        return None;
    }
    // A name carrying a separator would push the coordinate out of shape.
    if name.contains('/') {
        return None;
    }
    Some((namespace, name))
}

/// The revision to ask about, or `None` when the version is not a single concrete release.
///
/// Manifests hold ranges (`^1.2.3`, `>=2,<3`) as often as they hold versions, and a range is not
/// something ClearlyDefined can answer. Go module versions carry their `v` prefix.
fn revision(ecosystem: Ecosystem, version: &str) -> Option<String> {
    if version.is_empty() || version.len() > 64 {
        return None;
    }
    if version
        .chars()
        .any(|c| c.is_whitespace() || "^~*|,<>=()[]{}/\\".contains(c))
    {
        return None;
    }
    if !version
        .strip_prefix('v')
        .unwrap_or(version)
        .starts_with(|c: char| c.is_ascii_digit())
    {
        return None;
    }
    if ecosystem == Ecosystem::Golang && !version.starts_with('v') {
        return Some(format!("v{version}"));
    }
    Some(version.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::licenses::{LicenseCompatibility, OsiStatus};

    fn finding(ecosystem: Ecosystem, name: &str, version: &str) -> LicenseInfo {
        LicenseInfo {
            name: name.to_string(),
            version: version.to_string(),
            license: None,
            is_restrictive: false,
            compatibility: LicenseCompatibility::Unknown,
            osi_status: OsiStatus::Unknown,
            ecosystem,
            sub_project: None,
            qualifiers: Default::default(),
            stated_license: None,
        }
    }

    #[test]
    fn test_coordinates_per_ecosystem() {
        let cases = [
            (
                finding(Ecosystem::Cargo, "serde", "1.0.219"),
                "crate/cratesio/-/serde/1.0.219",
            ),
            (
                finding(Ecosystem::Npm, "lodash", "4.17.21"),
                "npm/npmjs/-/lodash/4.17.21",
            ),
            (
                finding(Ecosystem::Npm, "@babel/core", "7.24.0"),
                "npm/npmjs/@babel/core/7.24.0",
            ),
            (
                finding(Ecosystem::Pypi, "requests", "2.32.3"),
                "pypi/pypi/-/requests/2.32.3",
            ),
            (
                finding(
                    Ecosystem::Maven,
                    "com.fasterxml.jackson.core:jackson-databind",
                    "2.15.2",
                ),
                "maven/mavencentral/com.fasterxml.jackson.core/jackson-databind/2.15.2",
            ),
            (
                finding(Ecosystem::Gem, "rails", "7.1.0"),
                "gem/rubygems/-/rails/7.1.0",
            ),
            (
                finding(Ecosystem::Nuget, "Newtonsoft.Json", "13.0.3"),
                "nuget/nuget/-/Newtonsoft.Json/13.0.3",
            ),
            (
                finding(Ecosystem::Golang, "github.com/gorilla/mux", "v1.8.1"),
                "go/golang/github.com%2fgorilla/mux/v1.8.1",
            ),
        ];

        for (info, expected) in cases {
            assert_eq!(coordinates(&info).as_deref(), Some(expected));
        }
    }

    #[test]
    fn test_go_version_gains_its_v_prefix() {
        let info = finding(Ecosystem::Golang, "github.com/gorilla/mux", "1.8.1");
        assert_eq!(
            coordinates(&info).as_deref(),
            Some("go/golang/github.com%2fgorilla/mux/v1.8.1")
        );
    }

    #[test]
    fn test_unindexed_ecosystems_have_no_coordinate() {
        for ecosystem in [
            Ecosystem::Deb,
            Ecosystem::Rpm,
            Ecosystem::Apk,
            Ecosystem::Cran,
            Ecosystem::Conan,
            Ecosystem::Julia,
            Ecosystem::Generic,
        ] {
            let info = finding(ecosystem, "debian/libssl3", "3.0.15");
            assert_eq!(coordinates(&info), None, "{ecosystem:?}");
        }
    }

    #[test]
    fn test_version_ranges_are_not_asked_about() {
        for version in ["^1.2.3", ">=2.0", "1.0 - 2.0", "*", "latest", "", "~4.17"] {
            let info = finding(Ecosystem::Npm, "lodash", version);
            assert_eq!(coordinates(&info), None, "{version}");
        }
    }

    #[test]
    fn test_empty_name_has_no_coordinate() {
        assert_eq!(coordinates(&finding(Ecosystem::Npm, "  ", "1.0.0")), None);
    }

    #[test]
    fn test_maven_artifact_without_a_group_is_not_asked_about() {
        let info = finding(Ecosystem::Maven, "jackson-databind", "2.15.2");
        assert_eq!(coordinates(&info), None);
    }

    fn definition(declared: Option<&str>) -> Definition {
        Definition {
            licensed: Some(Licensed {
                declared: declared.map(str::to_string),
            }),
        }
    }

    #[test]
    fn test_declared_license_is_read() {
        assert_eq!(
            declared_license(&definition(Some("MIT OR Apache-2.0"))).as_deref(),
            Some("MIT OR Apache-2.0")
        );
    }

    #[test]
    fn test_non_answers_are_not_licenses() {
        for declared in ["NOASSERTION", "NONE", "OTHER", "unknown", "  ", ""] {
            assert_eq!(
                declared_license(&definition(Some(declared))),
                None,
                "{declared}"
            );
        }
        assert_eq!(declared_license(&definition(None)), None);
        assert_eq!(declared_license(&Definition { licensed: None }), None);
    }

    #[test]
    fn test_response_parses_into_definitions() {
        let body = r#"{
            "npm/npmjs/-/lodash/4.17.21": {
                "described": {"releaseDate": "2021-02-20"},
                "licensed": {"declared": "CC0-1.0 AND MIT"},
                "scores": {"effective": 87}
            },
            "npm/npmjs/-/nope/1.0.0": {
                "licensed": {"toolScore": {"total": 0}},
                "scores": {"effective": 0}
            }
        }"#;
        let definitions: HashMap<String, Definition> = serde_json::from_str(body).unwrap();
        assert_eq!(
            definitions
                .get("npm/npmjs/-/lodash/4.17.21")
                .and_then(declared_license)
                .as_deref(),
            Some("CC0-1.0 AND MIT")
        );
        assert_eq!(
            definitions
                .get("npm/npmjs/-/nope/1.0.0")
                .and_then(declared_license),
            None
        );
    }
    fn recorded(json: &str) -> BTreeMap<String, Value> {
        serde_json::from_str(json).unwrap()
    }

    #[test]
    fn test_merge_adds_licenses_and_placeholders() {
        let mut file = BTreeMap::new();
        let changed = merge_definitions(
            &mut file,
            [
                (
                    "crate/cratesio/-/a/1.0.0".to_string(),
                    Some("MIT".to_string()),
                ),
                ("crate/cratesio/-/b/1.0.0".to_string(), None),
            ],
        );
        assert_eq!(changed, 2);
        assert_eq!(file["crate/cratesio/-/a/1.0.0"], "MIT");
        assert_eq!(file["crate/cratesio/-/b/1.0.0"], PLACEHOLDER);
    }

    #[test]
    fn test_merge_never_replaces_a_recorded_license() {
        // A correction made by hand and an earlier answer in the service's own shape both stand.
        let mut file = recorded(
            r#"{
              "crate/cratesio/-/by-hand/1.0.0": "BSD-3-Clause",
              "crate/cratesio/-/harvested/1.0.0": {"licensed": {"declared": "Apache-2.0"}}
            }"#,
        );
        let before = file.clone();
        let changed = merge_definitions(
            &mut file,
            [
                (
                    "crate/cratesio/-/by-hand/1.0.0".to_string(),
                    Some("MIT".to_string()),
                ),
                ("crate/cratesio/-/harvested/1.0.0".to_string(), None),
            ],
        );
        assert_eq!(changed, 0);
        assert_eq!(file, before);
    }

    #[test]
    fn test_merge_fills_in_entries_that_answer_nothing() {
        let mut file = recorded(
            r#"{
              "crate/cratesio/-/placeholder/1.0.0": "NOASSERTION",
              "crate/cratesio/-/undeclared/1.0.0": {"licensed": {}},
              "crate/cratesio/-/still-unknown/1.0.0": "NOASSERTION"
            }"#,
        );
        let changed = merge_definitions(
            &mut file,
            [
                (
                    "crate/cratesio/-/placeholder/1.0.0".to_string(),
                    Some("MIT".to_string()),
                ),
                (
                    "crate/cratesio/-/undeclared/1.0.0".to_string(),
                    Some("ISC".to_string()),
                ),
                ("crate/cratesio/-/still-unknown/1.0.0".to_string(), None),
            ],
        );
        assert_eq!(changed, 2);
        assert_eq!(file["crate/cratesio/-/placeholder/1.0.0"], "MIT");
        assert_eq!(file["crate/cratesio/-/undeclared/1.0.0"], "ISC");
        assert_eq!(file["crate/cratesio/-/still-unknown/1.0.0"], PLACEHOLDER);
    }

    #[test]
    fn test_a_recorded_placeholder_reads_back_as_no_answer() {
        assert_eq!(entry_license(&Value::String(PLACEHOLDER.to_string())), None);
        assert_eq!(
            entry_license(&Value::String("MIT".to_string())).as_deref(),
            Some("MIT")
        );
    }
}

/// Live checks against the real service, skipped by default: `cargo test -- --ignored clearlydefined`.
///
/// They are the only way to catch the service changing its coordinate scheme or its response shape
/// out from under the parsing above, which no fixture can tell us.
#[cfg(test)]
mod live {
    use super::*;

    #[test]
    #[ignore = "needs network"]
    fn the_batch_endpoint_answers_every_coordinate_shape() {
        let batch: Vec<String> = [
            "crate/cratesio/-/serde/1.0.219",
            "npm/npmjs/@babel/core/7.24.0",
            "pypi/pypi/-/requests/2.32.3",
            "maven/mavencentral/com.fasterxml.jackson.core/jackson-databind/2.15.2",
            "gem/rubygems/-/rails/7.1.0",
            "nuget/nuget/-/Newtonsoft.Json/13.0.3",
            "go/golang/github.com%2fgorilla/mux/v1.8.1",
        ]
        .iter()
        .map(|c| c.to_string())
        .collect();

        let definitions = fetch_batch(&batch, &live_endpoint()).expect("batch request failed");
        for coordinate in &batch {
            let declared = definitions
                .get(coordinate)
                .and_then(declared_license)
                .unwrap_or_else(|| panic!("no declared license for {coordinate}"));
            assert!(!declared.is_empty());
        }
    }

    #[test]
    #[ignore = "needs network"]
    fn an_unknown_coordinate_answers_with_no_license() {
        let batch = vec!["npm/npmjs/-/feluda-not-a-real-package/9.9.9".to_string()];
        let definitions = fetch_batch(&batch, &live_endpoint()).expect("batch request failed");
        assert_eq!(definitions.get(&batch[0]).and_then(declared_license), None);
    }

    fn live_endpoint() -> String {
        match source().expect("enabled by default") {
            Source::Service(endpoint) => endpoint,
            Source::File(_) | Source::Update { .. } => {
                panic!("live test needs the service, not a file")
            }
        }
    }

    fn definitions_file(contents: &str) -> tempfile::NamedTempFile {
        let file = tempfile::NamedTempFile::new().expect("failed to create temp file");
        std::fs::write(file.path(), contents).expect("failed to write definitions file");
        file
    }

    fn pending(coordinates: &[&str]) -> Vec<(usize, String)> {
        coordinates
            .iter()
            .enumerate()
            .map(|(index, coordinate)| (index, coordinate.to_string()))
            .collect()
    }

    #[test]
    fn a_definitions_file_takes_both_shapes() {
        // What curl gets from the batch endpoint, and what a person writes by hand, side by side.
        let file = definitions_file(
            r#"{
              "crate/cratesio/-/harvested/1.0.0": {
                "described": {"releaseDate": "2026-01-01"},
                "licensed": {"declared": "Apache-2.0"},
                "scores": {"effective": 80}
              },
              "crate/cratesio/-/by-hand/2.0.0": "MIT",
              "crate/cratesio/-/undeclared/3.0.0": {"licensed": {}},
              "crate/cratesio/-/noassertion/4.0.0": "NOASSERTION"
            }"#,
        );
        let answers = lookup_in_file(
            &pending(&[
                "crate/cratesio/-/harvested/1.0.0",
                "crate/cratesio/-/by-hand/2.0.0",
                "crate/cratesio/-/undeclared/3.0.0",
                "crate/cratesio/-/noassertion/4.0.0",
                "crate/cratesio/-/absent/5.0.0",
            ]),
            file.path(),
        );

        assert_eq!(
            answers["crate/cratesio/-/harvested/1.0.0"].as_deref(),
            Some("Apache-2.0")
        );
        assert_eq!(
            answers["crate/cratesio/-/by-hand/2.0.0"].as_deref(),
            Some("MIT")
        );
        assert_eq!(answers["crate/cratesio/-/undeclared/3.0.0"], None);
        assert_eq!(answers["crate/cratesio/-/noassertion/4.0.0"], None);
        assert_eq!(answers["crate/cratesio/-/absent/5.0.0"], None);
    }

    #[test]
    fn an_unusable_definitions_file_answers_nothing() {
        let coordinates = pending(&["crate/cratesio/-/serde/1.0.219"]);

        let missing = Path::new("/nonexistent/clearlydefined.json");
        assert!(lookup_in_file(&coordinates, missing).is_empty());

        let malformed = definitions_file("not json");
        assert!(lookup_in_file(&coordinates, malformed.path()).is_empty());

        let wrong_shape = definitions_file(r#"["crate/cratesio/-/serde/1.0.219"]"#);
        assert!(lookup_in_file(&coordinates, wrong_shape.path()).is_empty());
    }

    #[test]
    #[serial_test::serial]
    fn a_configured_file_replaces_the_service() {
        temp_env::with_vars(
            [
                ("FELUDA_CLEARLYDEFINED_DEFINITIONS", Some("defs.json")),
                ("FELUDA_CLEARLYDEFINED_ENABLED", None::<&str>),
            ],
            || match source().expect("enabled by default") {
                Source::File(path) => assert_eq!(path, PathBuf::from("defs.json")),
                Source::Service(endpoint) | Source::Update { endpoint, .. } => {
                    panic!("service {endpoint} chosen over the file")
                }
            },
        );
    }
}
