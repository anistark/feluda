//! Configuration handling for Feluda
//!
//! This module provides functionality to load and manage configuration settings.
//! Configuration can be provided through:
//!
//! 1. Default values (built into the binary)
//! 2. `.feluda.toml` file in the project root
//! 3. Environment variables prefixed with `FELUDA_`
//!
//! # Configuration File Example
//!
//! ```toml
//! [licenses]
//! # Override the default list of restrictive licenses
//! restrictive = [
//!     "GPL-3.0",      # GNU General Public License v3.0
//!     "AGPL-3.0",     # GNU Affero General Public License v3.0
//!     "LGPL-3.0",     # GNU Lesser General Public License v3.0
//! ]
//!
//! # Licenses to ignore from analysis
//! ignore = [
//!     "MIT",          # MIT License
//!     "Apache-2.0",   # Apache License 2.0
//! ]
//!
//! # Teach Feluda a license text its built-in rules cannot place. Every marker in
//! # `match_all` must appear in the license file for the rule to match.
//! [[licenses.custom]]
//! id = "LicenseRef-acme-internal"
//! match_all = ["ACME CONFIDENTIAL", "Internal Use Only"]
//! restrictive = true
//!
//! [[dependencies.ignore]]
//! name = "github.com/opcotech/elemo-pre-mailer"
//! version = "v1.0.0"
//! reason = "This is within the same repo as the project, hence it shares the same license."
//!
//! [[dependencies.ignore]]
//! name = "something-else"
//! version = ""  # Empty version means ignore all versions of this dependency
//! reason = "We have a written acknowledgment from the author that we may use their code under our license."
//! ```
//!
//! # Environment Variables
//!
//! Configuration can be overridden using environment variables:
//!
//! ```sh
//! # Override restrictive licenses list
//! export FELUDA_LICENSES_RESTRICTIVE='["GPL-3.0","AGPL-3.0"]'
//! # Override ignore licenses list
//! export FELUDA_LICENSES_IGNORE='["MIT","Apache-2.0"]'
//! ```

use figment::{
    providers::{Env, Format, Serialized, Toml},
    Figment,
};
use serde::{Deserialize, Serialize};
use std::path::Path;

use crate::debug::{log, log_debug, log_error, FeludaError, FeludaResult, LogLevel};

/// Main configuration structure for Feluda
#[derive(Debug, Deserialize, Serialize, Default, Clone)]
pub struct FeludaConfig {
    #[serde(default)]
    pub licenses: LicenseConfig,
    #[serde(default)]
    pub dependencies: DependencyConfig,
    #[serde(default)]
    pub clearlydefined: ClearlyDefinedConfig,
    #[serde(default)]
    pub osi: OsiConfig,
    #[serde(default)]
    pub maven: MavenConfig,
    #[serde(default)]
    pub conan: ConanConfig,
    #[serde(default)]
    pub sbom: SbomConfig,
    #[serde(default)]
    pub timeouts: TimeoutConfig,
    #[serde(default)]
    pub strict: bool,
}

impl FeludaConfig {
    /// Validates the configuration for logical consistency and correctness
    pub fn validate(&self) -> FeludaResult<()> {
        self.licenses.validate()?;
        self.dependencies.validate()?;
        self.timeouts.validate()?;
        Ok(())
    }
}

/// Configuration for license-related settings
///
/// By default, the following licenses are considered restrictive:
/// - GPL-1.0
/// - GPL-2.0
/// - GPL-3.0
/// - AGPL-3.0
/// - LGPL-3.0
/// - MPL-2.0
/// - SEE LICENSE IN LICENSE
/// - CC-BY-SA-4.0
/// - EPL-2.0
///
/// This can be overridden via `.feluda.toml` or environment variables.
/// Whether unresolved licenses may be looked up in ClearlyDefined.
///
/// On by default: the lookup only runs for findings that already failed to resolve, and one
/// batched request answers a whole scan. Projects that must not talk to a third party service turn
/// it off here, or per run with `--no-clearlydefined`.
///
/// ```toml
/// [clearlydefined]
/// enabled = false
/// ```
///
/// `endpoint` points the lookup somewhere else: a mirror, a proxy, or a self-hosted instance. It
/// is the definitions endpoint, without a query string.
///
/// `definitions` replaces the service with a file, for a build that has no network at all. It is a
/// JSON object keyed by coordinate, holding either what `POST /definitions` returns for that
/// coordinate or just the declared license as a string. When it is set nothing is asked over the
/// network and the answer cache is not consulted: the file is the whole answer.
///
/// ```toml
/// [clearlydefined]
/// definitions = "clearlydefined.json"
/// ```
#[derive(Debug, Deserialize, Serialize, Clone)]
pub struct ClearlyDefinedConfig {
    #[serde(default = "default_true")]
    pub enabled: bool,
    #[serde(default = "default_clearlydefined_endpoint")]
    pub endpoint: String,
    // One word, not `definitions_file`: the environment layer splits keys on `_`, so a two word
    // field could never be set from `FELUDA_CLEARLYDEFINED_...`.
    #[serde(default)]
    pub definitions: Option<String>,
}

impl Default for ClearlyDefinedConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            endpoint: default_clearlydefined_endpoint(),
            definitions: None,
        }
    }
}

/// Configuration for the Open Source Initiative approval-list lookup.
///
/// `endpoint` can point at a mirror or proxy instead of the public OSI API. As with the rest of
/// Feluda's configuration, `FELUDA_OSI_ENDPOINT` overrides `.feluda.toml`.
///
/// ```toml
/// [osi]
/// endpoint = "https://opensource.org/api/licenses"
/// ```
#[derive(Debug, Deserialize, Serialize, Clone)]
pub struct OsiConfig {
    #[serde(default = "default_osi_endpoint")]
    pub endpoint: String,
}

impl Default for OsiConfig {
    fn default() -> Self {
        Self {
            endpoint: default_osi_endpoint(),
        }
    }
}

/// Which spec version `feluda sbom` writes when no flag names one.
///
/// ```toml
/// [sbom]
/// spdx = "2.2"
/// cyclonedx = "1.4"
/// ```
///
/// Unset means feluda's default: SPDX 2.3 and CycloneDX 1.6. The fields are one word each so
/// `FELUDA_SBOM_SPDX` and `FELUDA_SBOM_CYCLONEDX` can reach them.
#[derive(Debug, Deserialize, Serialize, Default, Clone)]
pub struct SbomConfig {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub spdx: Option<crate::sbom::SpdxVersion>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cyclonedx: Option<crate::sbom::CycloneDxVersion>,
}

fn default_true() -> bool {
    true
}

fn default_clearlydefined_endpoint() -> String {
    "https://api.clearlydefined.io/definitions".to_string()
}

fn default_osi_endpoint() -> String {
    "https://opensource.org/api/licenses".to_string()
}

/// Configuration for the Maven repository the POM lookups read.
///
/// `endpoint` can point at a mirror or proxy of Maven Central. As with the rest of Feluda's
/// configuration, `FELUDA_MAVEN_ENDPOINT` overrides `.feluda.toml`.
///
/// ```toml
/// [maven]
/// endpoint = "https://nexus.internal/repository/maven-public"
/// ```
#[derive(Debug, Deserialize, Serialize, Clone)]
pub struct MavenConfig {
    #[serde(default = "default_maven_endpoint")]
    pub endpoint: String,
}

impl Default for MavenConfig {
    fn default() -> Self {
        Self {
            endpoint: default_maven_endpoint(),
        }
    }
}

fn default_maven_endpoint() -> String {
    "https://repo1.maven.org/maven2".to_string()
}

/// Configuration for the Conan Center v2 API that Conan recipe lookups read.
///
/// `endpoint` can point at a mirror or proxy of Conan Center. As with the rest of Feluda's
/// configuration, `FELUDA_CONAN_ENDPOINT` overrides `.feluda.toml`.
///
/// ```toml
/// [conan]
/// endpoint = "https://conan.internal/artifactory/api/conan/conan-center"
/// ```
#[derive(Debug, Deserialize, Serialize, Clone)]
pub struct ConanConfig {
    #[serde(default = "default_conan_endpoint")]
    pub endpoint: String,
}

impl Default for ConanConfig {
    fn default() -> Self {
        Self {
            endpoint: default_conan_endpoint(),
        }
    }
}

fn default_conan_endpoint() -> String {
    "https://center2.conan.io".to_string()
}

/// How long a network request or an external command may take, in seconds.
///
/// ```toml
/// [timeouts]
/// connect = 7
/// request = 30
/// command = 300
/// ```
///
/// `connect` bounds opening a connection, so a registry that accepts none fails in seconds rather
/// than after the whole request timeout. `request` is the total for one request, on the clients
/// that set no shorter limit of their own. `command` is how long a command that lists dependencies
/// (`cargo metadata`, `go mod graph`, `dotnet list package`, `uv lock`, `npm ls`) may run; the
/// per package commands (`npm view`, `pkg-config`, `dpkg-query`) get `request`, since they stand in
/// for a registry request. Each field is one word so `FELUDA_TIMEOUTS_CONNECT` and friends can
/// reach it.
#[derive(Debug, Deserialize, Serialize, Clone, PartialEq)]
pub struct TimeoutConfig {
    #[serde(default = "default_connect_timeout")]
    pub connect: u64,
    #[serde(default = "default_request_timeout")]
    pub request: u64,
    #[serde(default = "default_command_timeout")]
    pub command: u64,
}

impl Default for TimeoutConfig {
    fn default() -> Self {
        Self {
            connect: default_connect_timeout(),
            request: default_request_timeout(),
            command: default_command_timeout(),
        }
    }
}

impl TimeoutConfig {
    pub fn validate(&self) -> FeludaResult<()> {
        for (name, value) in [
            ("connect", self.connect),
            ("request", self.request),
            ("command", self.command),
        ] {
            if value == 0 {
                return Err(FeludaError::Config(format!(
                    "timeouts.{name} must be greater than 0"
                )));
            }
        }
        Ok(())
    }
}

/// The `[timeouts]` section, read once for the process, for the HTTP clients and the external
/// commands alike.
pub fn timeouts() -> &'static TimeoutConfig {
    static TIMEOUTS: std::sync::OnceLock<TimeoutConfig> = std::sync::OnceLock::new();
    TIMEOUTS.get_or_init(|| {
        load_config()
            .map(|config| config.timeouts)
            .unwrap_or_default()
    })
}

fn default_connect_timeout() -> u64 {
    7
}

fn default_request_timeout() -> u64 {
    30
}

fn default_command_timeout() -> u64 {
    300
}

#[derive(Debug, Deserialize, Serialize, Clone)]
pub struct LicenseConfig {
    #[serde(default = "default_restrictive_licenses")]
    pub restrictive: Vec<String>,
    #[serde(default)]
    pub ignore: Vec<String>,
    #[serde(default)]
    pub custom: Vec<CustomLicense>,
}

impl Default for LicenseConfig {
    fn default() -> Self {
        Self {
            restrictive: default_restrictive_licenses(),
            ignore: Vec::new(),
            custom: Vec::new(),
        }
    }
}

/// A user-defined license definition.
///
/// Feluda's built-in content rules cover the common licenses, but some projects publish a license
/// text those rules cannot place: a bespoke internal license, a dual-license preamble wrapped
/// around a standard text, or a rewording of a known license. A custom definition names the
/// markers that identify such a text and the identifier to report when they are all present, so
/// the license resolves instead of landing in the report as Unknown.
///
/// ```toml
/// [[licenses.custom]]
/// id = "LicenseRef-acme-internal"
/// match_all = ["ACME CONFIDENTIAL", "Internal Use Only"]
/// restrictive = true
/// ```
///
/// Repeat the same `id` across several entries to accept more than one wording of one license;
/// the first entry whose markers all match wins, so list the most specific rules first.
#[derive(Debug, Deserialize, Serialize, Clone)]
pub struct CustomLicense {
    /// The identifier reported when this rule matches. Use the real SPDX id when the text is a
    /// known license Feluda's built-in rules miss, or a `LicenseRef-` prefixed id (the SPDX
    /// convention for licenses outside the register) for something bespoke.
    pub id: String,
    /// Markers that must **all** appear in the license text for the rule to match. Matching is
    /// case-sensitive and on plain substrings, so lift distinctive phrases straight out of the
    /// license text.
    #[serde(default)]
    pub match_all: Vec<String>,
    /// Whether a match counts as restrictive. Leave it out to classify `id` the usual way,
    /// through the license registry and the `restrictive` list above.
    #[serde(default)]
    pub restrictive: Option<bool>,
}

impl LicenseConfig {
    /// Validates the license configuration
    pub fn validate(&self) -> FeludaResult<()> {
        // Check for empty restrictive licenses list
        if self.restrictive.is_empty() {
            log(
                LogLevel::Warn,
                "No restrictive licenses configured - all licenses will be considered acceptable",
            );
        }

        // Check for duplicate licenses in restrictive list
        let mut seen = std::collections::HashSet::new();
        let mut duplicates = Vec::new();

        for license in &self.restrictive {
            if license.trim().is_empty() {
                return Err(FeludaError::Config(
                    "Empty license string found in restrictive licenses list".to_string(),
                ));
            }

            if !seen.insert(license) {
                duplicates.push(license.clone());
            }
        }

        if !duplicates.is_empty() {
            return Err(FeludaError::Config(format!(
                "Duplicate licenses found in restrictive list: {}",
                duplicates.join(", ")
            )));
        }

        // Validate license format for restrictive licenses (basic SPDX-like validation)
        for license in &self.restrictive {
            if !Self::is_valid_license_identifier(license) {
                log(
                    LogLevel::Warn,
                    &format!("License '{license}' may not be a valid SPDX identifier"),
                );
            }
        }

        // Validate ignore licenses list
        let mut ignore_seen = std::collections::HashSet::new();
        let mut ignore_duplicates = Vec::new();

        for license in &self.ignore {
            if license.trim().is_empty() {
                return Err(FeludaError::Config(
                    "Empty license string found in ignore licenses list".to_string(),
                ));
            }

            if !ignore_seen.insert(license) {
                ignore_duplicates.push(license.clone());
            }
        }

        if !ignore_duplicates.is_empty() {
            return Err(FeludaError::Config(format!(
                "Duplicate licenses found in ignore list: {}",
                ignore_duplicates.join(", ")
            )));
        }

        // Validate license format for ignore licenses
        for license in &self.ignore {
            if !Self::is_valid_license_identifier(license) {
                log(
                    LogLevel::Warn,
                    &format!(
                        "License '{license}' in ignore list may not be a valid SPDX identifier"
                    ),
                );
            }
        }

        // Check for overlap between restrictive and ignore lists
        let restrictive_set: std::collections::HashSet<_> = self.restrictive.iter().collect();
        let ignore_set: std::collections::HashSet<_> = self.ignore.iter().collect();
        let overlap: Vec<_> = restrictive_set
            .intersection(&ignore_set)
            .map(|s| s.to_string())
            .collect();

        if !overlap.is_empty() {
            log(
                LogLevel::Warn,
                &format!(
                    "Licenses found in both restrictive and ignore lists will be ignored: {}",
                    overlap.join(", ")
                ),
            );
        }

        self.validate_custom()?;

        log_debug("License configuration validation passed", &self.restrictive);
        log_debug("Ignore licenses configuration", &self.ignore);
        Ok(())
    }

    /// Validates the user-defined license definitions.
    ///
    /// A rule with no markers would match every license text, so it is rejected outright rather
    /// than silently relabelling the whole report.
    fn validate_custom(&self) -> FeludaResult<()> {
        for rule in &self.custom {
            if rule.id.trim().is_empty() {
                return Err(FeludaError::Config(
                    "Custom license definition is missing an 'id'".to_string(),
                ));
            }

            if rule.match_all.is_empty() {
                return Err(FeludaError::Config(format!(
                    "Custom license '{}' has no 'match_all' markers, which would match every \
                     license text",
                    rule.id
                )));
            }

            if rule.match_all.iter().any(|marker| marker.trim().is_empty()) {
                return Err(FeludaError::Config(format!(
                    "Custom license '{}' has an empty marker in 'match_all'",
                    rule.id
                )));
            }
        }

        // Two rules sharing an id are how one license with several wordings is expressed, so only
        // a fully duplicated rule is worth mentioning.
        let mut seen = std::collections::HashSet::new();
        for rule in &self.custom {
            if !seen.insert((&rule.id, &rule.match_all)) {
                log(
                    LogLevel::Warn,
                    &format!(
                        "Duplicate custom license definition for '{}' will never be reached",
                        rule.id
                    ),
                );
            }
        }

        if !self.custom.is_empty() {
            log_debug("Custom license definitions", &self.custom.len());
        }
        Ok(())
    }

    /// Basic validation for license identifiers
    fn is_valid_license_identifier(license: &str) -> bool {
        let license = license.trim();

        // Special cases that are valid but don't follow standard patterns
        if matches!(
            license,
            "SEE LICENSE IN LICENSE" | "UNLICENSED" | "NOASSERTION"
        ) {
            return true;
        }

        // Basic pattern: should contain only alphanumeric, dots, hyphens, plus, parentheses
        // TODO: Improve with a full SPDX regex
        license
            .chars()
            .all(|c| c.is_alphanumeric() || matches!(c, '.' | '-' | '+' | '(' | ')' | '_'))
            && !license.is_empty()
            && license.len() <= 100
    }
}

/// Configuration for dependency-related settings
#[derive(Debug, Deserialize, Serialize, Clone)]
pub struct DependencyConfig {
    /// Maximum depth for transitive dependency resolution
    /// Default is 10 levels deep
    #[serde(default = "default_max_depth")]
    pub max_depth: u32,
    /// How many license lookups run at once, across every analyzer in the run.
    /// One word so `FELUDA_DEPENDENCIES_CONCURRENCY` can reach it. Default is 8.
    #[serde(default = "default_concurrency")]
    pub concurrency: usize,
    /// Dependencies to exclude from license scanning
    #[serde(default)]
    pub ignore: Vec<IgnoreDependency>,
}

/// Configuration for a dependency to ignore
#[derive(Debug, Deserialize, Serialize, Clone)]
pub struct IgnoreDependency {
    /// The name/identifier of the dependency (e.g., "github.com/opcotech/elemo-pre-mailer")
    pub name: String,
    /// The version of the dependency. Leave empty to ignore all versions.
    #[serde(default)]
    pub version: String,
    /// Reason for ignoring this dependency
    #[serde(default)]
    pub reason: String,
}

impl Default for DependencyConfig {
    fn default() -> Self {
        Self {
            max_depth: default_max_depth(),
            concurrency: default_concurrency(),
            ignore: Vec::new(),
        }
    }
}

impl DependencyConfig {
    /// Validates the dependency configuration
    pub fn validate(&self) -> FeludaResult<()> {
        // Validate max_depth is within reasonable bounds
        if self.max_depth == 0 {
            return Err(FeludaError::Config(
                "max_depth must be greater than 0".to_string(),
            ));
        }

        if self.max_depth > 100 {
            return Err(FeludaError::Config(
                "max_depth must be 100 or less to prevent excessive resource usage".to_string(),
            ));
        }

        if self.max_depth > 50 {
            log(
                LogLevel::Warn,
                &format!(
                    "max_depth of {} is quite high and may impact performance",
                    self.max_depth
                ),
            );
        }

        if self.concurrency == 0 {
            return Err(FeludaError::Config(
                "concurrency must be greater than 0".to_string(),
            ));
        }

        if self.concurrency > MAX_CONCURRENCY {
            return Err(FeludaError::Config(format!(
                "concurrency must be {MAX_CONCURRENCY} or less: registries answer a burst that \
                 size with rate limits"
            )));
        }

        // Validate ignore dependencies
        for dep in self.ignore.iter() {
            if dep.name.trim().is_empty() {
                return Err(FeludaError::Config(
                    "Empty dependency name found in ignore list".to_string(),
                ));
            }

            // Warn if reason is empty
            if dep.reason.trim().is_empty() {
                log(
                    LogLevel::Warn,
                    &format!(
                        "Dependency '{}' in ignore list has no reason specified",
                        dep.name
                    ),
                );
            }
        }

        // Check for duplicate dependencies in ignore list
        let mut seen = std::collections::HashSet::new();
        let mut duplicates = Vec::new();

        for dep in &self.ignore {
            let key = (dep.name.clone(), dep.version.clone());
            if !seen.insert(key.clone()) {
                duplicates.push(format!("{}@{}", dep.name, dep.version));
            }
        }

        if !duplicates.is_empty() {
            return Err(FeludaError::Config(format!(
                "Duplicate dependencies found in ignore list: {}",
                duplicates.join(", ")
            )));
        }

        if !self.ignore.is_empty() {
            log_debug("Dependency ignore list", &self.ignore.len());
        }

        log_debug(
            "Dependency configuration validation passed",
            &self.max_depth,
        );
        Ok(())
    }

    /// Check if a dependency should be ignored based on configuration
    /// Returns true if the dependency matches an ignore rule (name and optionally version)
    pub fn should_ignore_dependency(&self, name: &str, version: Option<&str>) -> bool {
        self.ignore.iter().any(|ignored| {
            // Match by name (case-sensitive)
            if ignored.name != name {
                return false;
            }

            // If version is specified in ignore rule, match exactly
            if !ignored.version.is_empty() {
                return version.is_some_and(|v| v == ignored.version);
            }

            // If version is empty in ignore rule, ignore all versions
            true
        })
    }
}

/// Returns the default maximum depth for dependency resolution
fn default_max_depth() -> u32 {
    10
}

/// The upper bound on `dependencies.concurrency`.
const MAX_CONCURRENCY: usize = 64;

/// Returns the default number of license lookups in flight at once.
///
/// pkg.go.dev answers bursts with 429, and every 429 is a pause before asking again, so more
/// threads can mean more pausing. Eight cut a first scan of the 100 module Go rung from 170 s to 20 s with no 429s.
fn default_concurrency() -> usize {
    8
}

/// Returns the default list of restrictive licenses
fn default_restrictive_licenses() -> Vec<String> {
    // Matching is a substring test, so an entry covers every id that contains it: "GPL-2.0" also
    // catches "GPL-2.0-only", "GPL-2.0-or-later", "LGPL-2.0" and "AGPL-2.0". This list is the
    // fallback used whenever the GitHub license registry is unreachable, so the GPL family has to
    // be complete here: a missing version means a copyleft dependency is reported as permissive on
    // any offline or rate limited run.
    let licenses = vec![
        "GPL-1.0",
        "GPL-2.0",
        "GPL-3.0",
        "AGPL-3.0",
        "LGPL-3.0",
        "MPL-2.0",
        "SEE LICENSE IN LICENSE",
        "CC-BY-SA-4.0",
        "EPL-2.0",
    ]
    .into_iter()
    .map(String::from)
    .collect();

    log_debug("Default restrictive licenses", &licenses);
    licenses
}

/// Loads the configuration using the following providers (in order of precedence):
///
/// 1. Environment variables prefixed with `FELUDA_`
/// 2. `.feluda.toml` file in the project root
/// 3. Default values
///
/// # Environment Variables
///
/// Environment variables are transformed by:
/// 1. Removing the `FELUDA_` prefix
/// 2. Converting to lowercase
/// 3. Converting underscores to dots for nested keys
///
/// For example:
/// - `FELUDA_LICENSES_RESTRICTIVE` -> `licenses.restrictive`
pub fn load_config() -> FeludaResult<FeludaConfig> {
    log(LogLevel::Info, "Loading Feluda configuration");

    // Start with default values
    let mut figment = Figment::new().merge(Serialized::defaults(FeludaConfig::default()));

    // Check if .feluda.toml exists and add it if it does
    let config_path = Path::new(".feluda.toml");
    if config_path.exists() {
        log(
            LogLevel::Info,
            &format!("Found configuration file: {}", config_path.display()),
        );
        figment = figment.merge(Toml::file(config_path));
    } else {
        log(LogLevel::Info, "No .feluda.toml file found, using defaults");
    }

    // Add environment variables
    figment = figment.merge(Env::prefixed("FELUDA_").split("_"));
    log(LogLevel::Info, "Checking for FELUDA_ environment variables");

    // Extract the final configuration
    match figment.extract::<FeludaConfig>() {
        Ok(config) => {
            log(LogLevel::Info, "Configuration loaded successfully");
            log_debug("Loaded configuration", &config);

            // Validate the configuration
            if let Err(e) = config.validate() {
                log_error("Configuration validation failed", &e);
                return Err(e);
            }

            log(LogLevel::Info, "Configuration validation passed");
            Ok(config)
        }
        Err(e) => {
            log_error("Failed to extract configuration", &e);
            Err(FeludaError::Config(format!(
                "Failed to extract configuration: {e}"
            )))
        }
    }
}

// Remove the unused function
// Keep it in the tests but commented out for reference
// pub fn has_env_var(var_name: &str) -> bool {
//     std::env::var(format!("FELUDA_{}", var_name)).is_ok()
// }

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use tempfile::TempDir;

    fn setup() -> TempDir {
        let dir = tempfile::tempdir().unwrap();
        std::env::set_current_dir(dir.path()).unwrap();
        dir
    }

    #[test]
    fn test_default_config() {
        temp_env::with_var("FELUDA_LICENSES_RESTRICTIVE", None::<&str>, || {
            let dir = setup();
            std::env::set_current_dir(dir.path()).unwrap();

            let config = load_config().unwrap();
            assert_eq!(config.licenses.restrictive.len(), 9);
            assert!(config.licenses.restrictive.contains(&"GPL-3.0".to_string()));
        });
    }

    #[test]
    fn test_toml_config() {
        temp_env::with_var("FELUDA_LICENSES_RESTRICTIVE", None::<&str>, || {
            let dir = setup();
            std::env::set_current_dir(dir.path()).unwrap();

            fs::write(
                ".feluda.toml",
                r#"[licenses]
restrictive = ["TEST-1.0", "TEST-2.0"]

[dependencies]
max_depth = 5"#,
            )
            .unwrap();

            let config = load_config().unwrap();
            assert_eq!(config.licenses.restrictive.len(), 2);
            assert!(config
                .licenses
                .restrictive
                .contains(&"TEST-1.0".to_string()));
            assert!(config
                .licenses
                .restrictive
                .contains(&"TEST-2.0".to_string()));
            assert_eq!(config.dependencies.max_depth, 5);
        });
    }

    #[test]
    fn test_sbom_versions_from_toml_and_env() {
        temp_env::with_vars(
            vec![
                ("FELUDA_SBOM_SPDX", None::<&str>),
                ("FELUDA_SBOM_CYCLONEDX", None::<&str>),
            ],
            || {
                let dir = setup();
                std::env::set_current_dir(dir.path()).unwrap();

                // Unset: the writers fall back to their own defaults.
                let config = load_config().unwrap();
                assert!(config.sbom.spdx.is_none());
                assert!(config.sbom.cyclonedx.is_none());

                // Quoted or not, a version reads the same.
                fs::write(".feluda.toml", "[sbom]\nspdx = \"2.2\"\ncyclonedx = 1.4\n").unwrap();
                let config = load_config().unwrap();
                assert_eq!(config.sbom.spdx, Some(crate::sbom::SpdxVersion::V2_2));
                assert_eq!(
                    config.sbom.cyclonedx,
                    Some(crate::sbom::CycloneDxVersion::V1_4)
                );

                // The environment wins over the file.
                temp_env::with_var("FELUDA_SBOM_CYCLONEDX", Some("1.7"), || {
                    let config = load_config().unwrap();
                    assert_eq!(
                        config.sbom.cyclonedx,
                        Some(crate::sbom::CycloneDxVersion::V1_7)
                    );
                });
            },
        );
    }

    #[test]
    fn test_osi_endpoint_from_toml_and_env() {
        temp_env::with_var("FELUDA_OSI_ENDPOINT", None::<&str>, || {
            let dir = setup();
            std::env::set_current_dir(dir.path()).unwrap();

            let config = load_config().unwrap();
            assert_eq!(config.osi.endpoint, "https://opensource.org/api/licenses");

            fs::write(
                ".feluda.toml",
                "[osi]\nendpoint = \"https://osi.example.test/licenses\"\n",
            )
            .unwrap();
            let config = load_config().unwrap();
            assert_eq!(config.osi.endpoint, "https://osi.example.test/licenses");

            temp_env::with_var(
                "FELUDA_OSI_ENDPOINT",
                Some("https://osi-env.example.test/licenses"),
                || {
                    let config = load_config().unwrap();
                    assert_eq!(config.osi.endpoint, "https://osi-env.example.test/licenses");
                },
            );
        });
    }

    #[test]
    fn test_conan_endpoint_from_toml_and_env() {
        temp_env::with_var("FELUDA_CONAN_ENDPOINT", None::<&str>, || {
            let dir = setup();
            std::env::set_current_dir(dir.path()).unwrap();

            let config = load_config().unwrap();
            assert_eq!(config.conan.endpoint, "https://center2.conan.io");

            fs::write(
                ".feluda.toml",
                "[conan]\nendpoint = \"https://conan.example.test\"\n",
            )
            .unwrap();
            let config = load_config().unwrap();
            assert_eq!(config.conan.endpoint, "https://conan.example.test");

            temp_env::with_var(
                "FELUDA_CONAN_ENDPOINT",
                Some("https://conan-env.example.test"),
                || {
                    let config = load_config().unwrap();
                    assert_eq!(config.conan.endpoint, "https://conan-env.example.test");
                },
            );
        });
    }

    #[test]
    fn test_concurrency_from_toml_and_env() {
        temp_env::with_var("FELUDA_DEPENDENCIES_CONCURRENCY", None::<&str>, || {
            let dir = setup();
            std::env::set_current_dir(dir.path()).unwrap();

            let config = load_config().unwrap();
            assert_eq!(config.dependencies.concurrency, 8);

            fs::write(".feluda.toml", "[dependencies]\nconcurrency = 4\n").unwrap();
            let config = load_config().unwrap();
            assert_eq!(config.dependencies.concurrency, 4);

            temp_env::with_var("FELUDA_DEPENDENCIES_CONCURRENCY", Some("16"), || {
                let config = load_config().unwrap();
                assert_eq!(config.dependencies.concurrency, 16);
            });
        });
    }

    #[test]
    fn test_timeouts_from_toml_and_env() {
        temp_env::with_vars(
            [
                ("FELUDA_TIMEOUTS_CONNECT", None::<&str>),
                ("FELUDA_TIMEOUTS_REQUEST", None),
                ("FELUDA_TIMEOUTS_COMMAND", None),
            ],
            || {
                let dir = setup();
                std::env::set_current_dir(dir.path()).unwrap();

                let config = load_config().unwrap();
                assert_eq!(config.timeouts, TimeoutConfig::default());
                assert_eq!(config.timeouts.connect, 7);

                fs::write(".feluda.toml", "[timeouts]\nconnect = 3\nrequest = 60\n").unwrap();
                let config = load_config().unwrap();
                assert_eq!(config.timeouts.connect, 3);
                assert_eq!(config.timeouts.request, 60);
                assert_eq!(config.timeouts.command, 300);

                temp_env::with_var("FELUDA_TIMEOUTS_CONNECT", Some("2"), || {
                    assert_eq!(load_config().unwrap().timeouts.connect, 2);
                });

                fs::write(".feluda.toml", "[timeouts]\nrequest = 0\n").unwrap();
                let err = load_config().unwrap_err().to_string();
                assert!(
                    err.contains("timeouts.request must be greater than 0"),
                    "{err}"
                );
            },
        );
    }

    #[test]
    fn test_unsupported_sbom_version_is_rejected() {
        temp_env::with_var("FELUDA_SBOM_SPDX", None::<&str>, || {
            let dir = setup();
            std::env::set_current_dir(dir.path()).unwrap();

            fs::write(".feluda.toml", "[sbom]\nspdx = \"2.1\"\n").unwrap();
            let error = load_config().unwrap_err().to_string();
            assert!(
                error.contains("unsupported SPDX version '2.1', expected one of 2.2, 2.3, 3.0"),
                "{error}"
            );
        });
    }

    #[test]
    fn test_env_config() {
        temp_env::with_vars(
            vec![(
                "FELUDA_LICENSES_RESTRICTIVE",
                Some(r#"["ENV-1.0","ENV-2.0"]"#),
            )],
            || {
                let dir = setup();
                std::env::set_current_dir(dir.path()).unwrap();

                let config = load_config().unwrap();
                assert_eq!(config.licenses.restrictive.len(), 2);
                assert!(config.licenses.restrictive.contains(&"ENV-1.0".to_string()));
                assert!(config.licenses.restrictive.contains(&"ENV-2.0".to_string()));
            },
        );
    }

    #[test]
    fn test_env_overrides_toml() {
        temp_env::with_var(
            "FELUDA_LICENSES_RESTRICTIVE",
            Some(r#"["ENV-1.0"]"#),
            || {
                let dir = setup();
                std::env::set_current_dir(dir.path()).unwrap();

                fs::write(
                    ".feluda.toml",
                    r#"[licenses]
restrictive = ["TOML-1.0", "TOML-2.0"]"#,
                )
                .unwrap();

                let config = load_config().unwrap();
                assert_eq!(config.licenses.restrictive.len(), 1);
                assert!(config.licenses.restrictive.contains(&"ENV-1.0".to_string()));
            },
        );
    }

    #[test]
    fn test_license_config_default() {
        let config = LicenseConfig::default();
        assert_eq!(config.restrictive.len(), 9);
        assert!(config.restrictive.contains(&"GPL-3.0".to_string()));
        assert!(config.restrictive.contains(&"AGPL-3.0".to_string()));
        assert!(config.restrictive.contains(&"LGPL-3.0".to_string()));
        assert!(config.restrictive.contains(&"MPL-2.0".to_string()));
        assert!(config
            .restrictive
            .contains(&"SEE LICENSE IN LICENSE".to_string()));
        assert!(config.restrictive.contains(&"CC-BY-SA-4.0".to_string()));
        assert!(config.restrictive.contains(&"EPL-2.0".to_string()));
    }

    #[test]
    fn test_feluda_config_default() {
        let config = FeludaConfig::default();
        assert_eq!(config.licenses.restrictive.len(), 9);
    }

    #[test]
    fn test_default_restrictive_licenses() {
        let licenses = default_restrictive_licenses();
        assert_eq!(licenses.len(), 9);
        assert!(licenses.contains(&"GPL-1.0".to_string()));
        assert!(licenses.contains(&"GPL-2.0".to_string()));
        assert!(licenses.contains(&"GPL-3.0".to_string()));
        assert!(licenses.contains(&"AGPL-3.0".to_string()));
        assert!(licenses.contains(&"LGPL-3.0".to_string()));
        assert!(licenses.contains(&"MPL-2.0".to_string()));
        assert!(licenses.contains(&"SEE LICENSE IN LICENSE".to_string()));
        assert!(licenses.contains(&"CC-BY-SA-4.0".to_string()));
        assert!(licenses.contains(&"EPL-2.0".to_string()));
    }

    #[test]
    fn test_load_config_missing_file() {
        temp_env::with_var("FELUDA_LICENSES_RESTRICTIVE", None::<&str>, || {
            let dir = tempfile::tempdir().unwrap();
            std::env::set_current_dir(dir.path()).unwrap();

            let config = load_config().unwrap();

            assert_eq!(config.licenses.restrictive.len(), 9);
            assert!(config.licenses.restrictive.contains(&"GPL-3.0".to_string()));
        });
    }

    #[test]
    fn test_load_config_invalid_toml() {
        temp_env::with_var("FELUDA_LICENSES_RESTRICTIVE", None::<&str>, || {
            let dir = tempfile::tempdir().unwrap();
            std::env::set_current_dir(dir.path()).unwrap();

            fs::write(".feluda.toml", "invalid toml content [[[").unwrap();

            let result = load_config();
            assert!(result.is_err());
        });
    }

    #[test]
    fn test_load_config_partial_toml() {
        temp_env::with_var("FELUDA_LICENSES_RESTRICTIVE", None::<&str>, || {
            let dir = tempfile::tempdir().unwrap();
            std::env::set_current_dir(dir.path()).unwrap();

            fs::write(
                ".feluda.toml",
                r#"# This is a comment
[other_section]
some_field = "value"
"#,
            )
            .unwrap();

            let config = load_config().unwrap();

            assert_eq!(config.licenses.restrictive.len(), 9);
        });
    }

    #[test]
    fn test_load_config_empty_restrictive_list() {
        temp_env::with_var("FELUDA_LICENSES_RESTRICTIVE", None::<&str>, || {
            let dir = tempfile::tempdir().unwrap();
            std::env::set_current_dir(dir.path()).unwrap();

            fs::write(
                ".feluda.toml",
                r#"[licenses]
restrictive = []"#,
            )
            .unwrap();

            let config = load_config().unwrap();
            assert_eq!(config.licenses.restrictive.len(), 0);
        });
    }

    #[test]
    fn test_load_config_env_invalid_json() {
        temp_env::with_var("FELUDA_LICENSES_RESTRICTIVE", Some("invalid json"), || {
            let dir = tempfile::tempdir().unwrap();
            std::env::set_current_dir(dir.path()).unwrap();

            let result = load_config();
            assert!(result.is_err());
        });
    }

    #[test]
    fn test_load_config_nested_env_variables() {
        temp_env::with_vars(
            vec![
                ("FELUDA_LICENSES_RESTRICTIVE", Some(r#"["CUSTOM-1.0"]"#)),
                ("FELUDA_OTHER_SETTING", Some("value")),
            ],
            || {
                let dir = tempfile::tempdir().unwrap();
                std::env::set_current_dir(dir.path()).unwrap();

                let config = load_config().unwrap();
                assert_eq!(config.licenses.restrictive.len(), 1);
                assert!(config
                    .licenses
                    .restrictive
                    .contains(&"CUSTOM-1.0".to_string()));
            },
        );
    }

    #[test]
    fn test_load_config_precedence_order() {
        // Test that environment variables override TOML config
        temp_env::with_var(
            "FELUDA_LICENSES_RESTRICTIVE",
            Some(r#"["ENV-LICENSE"]"#),
            || {
                let dir = tempfile::tempdir().unwrap();
                std::env::set_current_dir(dir.path()).unwrap();

                // Create TOML with different values
                fs::write(
                    ".feluda.toml",
                    r#"[licenses]
restrictive = ["TOML-LICENSE-1", "TOML-LICENSE-2"]"#,
                )
                .unwrap();

                let config = load_config().unwrap();

                // Should use environment variable value, not TOML
                assert_eq!(config.licenses.restrictive.len(), 1);
                assert!(config
                    .licenses
                    .restrictive
                    .contains(&"ENV-LICENSE".to_string()));
                assert!(!config
                    .licenses
                    .restrictive
                    .contains(&"TOML-LICENSE-1".to_string()));
            },
        );
    }

    #[test]
    fn test_config_serialization() {
        let config = FeludaConfig {
            clearlydefined: ClearlyDefinedConfig::default(),
            osi: OsiConfig::default(),
            maven: MavenConfig::default(),
            conan: ConanConfig::default(),
            sbom: SbomConfig::default(),
            timeouts: TimeoutConfig::default(),
            strict: false,
            licenses: LicenseConfig {
                restrictive: vec!["TEST-1.0".to_string(), "TEST-2.0".to_string()],
                ignore: Vec::new(),
                custom: Vec::new(),
            },
            dependencies: DependencyConfig {
                max_depth: 5,
                concurrency: default_concurrency(),
                ignore: Vec::new(),
            },
        };

        // Test that config can be serialized and deserialized
        let serialized = toml::to_string(&config).unwrap();
        assert!(serialized.contains("TEST-1.0"));
        assert!(serialized.contains("TEST-2.0"));

        let deserialized: FeludaConfig = toml::from_str(&serialized).unwrap();
        assert_eq!(deserialized.licenses.restrictive.len(), 2);
        assert!(deserialized
            .licenses
            .restrictive
            .contains(&"TEST-1.0".to_string()));
    }

    #[test]
    fn test_config_debug_output() {
        let config = FeludaConfig::default();
        let debug_str = format!("{config:?}");

        assert!(debug_str.contains("FeludaConfig"));
        assert!(debug_str.contains("licenses"));
        assert!(debug_str.contains("restrictive"));
    }

    #[test]
    fn test_license_config_serde() {
        let config = LicenseConfig {
            restrictive: vec!["MIT".to_string(), "Apache-2.0".to_string()],
            ignore: Vec::new(),
            custom: Vec::new(),
        };

        let json = serde_json::to_string(&config).unwrap();
        assert!(json.contains("MIT"));
        assert!(json.contains("Apache-2.0"));

        let deserialized: LicenseConfig = serde_json::from_str(&json).unwrap();
        assert_eq!(deserialized.restrictive.len(), 2);
    }

    #[test]
    fn test_load_config_with_comments() {
        temp_env::with_var("FELUDA_LICENSES_RESTRICTIVE", None::<&str>, || {
            let dir = tempfile::tempdir().unwrap();
            std::env::set_current_dir(dir.path()).unwrap();

            fs::write(
                ".feluda.toml",
                r#"# Feluda configuration file
# This file configures license checking behavior

[licenses]
# List of licenses that are considered restrictive
restrictive = [
    "GPL-3.0",      # GNU General Public License
    "CUSTOM-1.0",   # Custom restrictive license
]
"#,
            )
            .unwrap();

            let config = load_config().unwrap();
            assert_eq!(config.licenses.restrictive.len(), 2);
            assert!(config.licenses.restrictive.contains(&"GPL-3.0".to_string()));
            assert!(config
                .licenses
                .restrictive
                .contains(&"CUSTOM-1.0".to_string()));
        });
    }

    #[test]
    fn test_load_config_env_array_format() {
        temp_env::with_var(
            "FELUDA_LICENSES_RESTRICTIVE",
            Some(r#"["License-1", "License-2", "License-3"]"#),
            || {
                let dir = tempfile::tempdir().unwrap();
                std::env::set_current_dir(dir.path()).unwrap();

                let config = load_config().unwrap();
                assert_eq!(config.licenses.restrictive.len(), 3);
                assert!(config
                    .licenses
                    .restrictive
                    .contains(&"License-1".to_string()));
                assert!(config
                    .licenses
                    .restrictive
                    .contains(&"License-2".to_string()));
                assert!(config
                    .licenses
                    .restrictive
                    .contains(&"License-3".to_string()));
            },
        );
    }

    #[test]
    fn test_load_config_case_sensitivity() {
        temp_env::with_vars(
            vec![
                ("FELUDA_LICENSES_RESTRICTIVE", None::<&str>),
                ("OTHER_LICENSES_RESTRICTIVE", Some(r#"["WRONG-PREFIX"]"#)),
            ],
            || {
                let dir = tempfile::tempdir().unwrap();
                std::env::set_current_dir(dir.path()).unwrap();

                let config = load_config().unwrap();

                assert_eq!(config.licenses.restrictive.len(), 9);
                assert!(config.licenses.restrictive.contains(&"GPL-3.0".to_string()));
                assert!(!config
                    .licenses
                    .restrictive
                    .contains(&"WRONG-PREFIX".to_string()));
            },
        );
    }

    // Validation tests
    #[test]
    fn test_license_config_validation_empty_list() {
        let config = LicenseConfig {
            restrictive: vec![],
            ignore: Vec::new(),
            custom: Vec::new(),
        };
        // Empty list should pass validation but generate a warning
        assert!(config.validate().is_ok());
    }

    #[test]
    fn test_license_config_validation_empty_license() {
        let config = LicenseConfig {
            restrictive: vec!["MIT".to_string(), "".to_string(), "GPL-3.0".to_string()],
            ignore: Vec::new(),
            custom: Vec::new(),
        };
        let result = config.validate();
        assert!(result.is_err());
        assert!(result
            .unwrap_err()
            .to_string()
            .contains("Empty license string"));
    }

    #[test]
    fn test_license_config_validation_duplicate_licenses() {
        let config = LicenseConfig {
            restrictive: vec![
                "MIT".to_string(),
                "GPL-3.0".to_string(),
                "MIT".to_string(),
                "Apache-2.0".to_string(),
            ],
            ignore: Vec::new(),
            custom: Vec::new(),
        };
        let result = config.validate();
        assert!(result.is_err());
        let error_msg = result.unwrap_err().to_string();
        assert!(error_msg.contains("Duplicate licenses"));
        assert!(error_msg.contains("MIT"));
    }

    #[test]
    fn test_license_config_validation_valid_licenses() {
        let config = LicenseConfig {
            restrictive: vec![
                "MIT".to_string(),
                "Apache-2.0".to_string(),
                "GPL-3.0".to_string(),
                "SEE LICENSE IN LICENSE".to_string(),
            ],
            ignore: Vec::new(),
            custom: Vec::new(),
        };
        assert!(config.validate().is_ok());
    }

    fn custom_license_config(custom: Vec<CustomLicense>) -> LicenseConfig {
        LicenseConfig {
            custom,
            ..Default::default()
        }
    }

    #[test]
    fn test_custom_license_validation_accepts_a_well_formed_rule() {
        let config = custom_license_config(vec![CustomLicense {
            id: "LicenseRef-acme-internal".to_string(),
            match_all: vec!["ACME CONFIDENTIAL".to_string()],
            restrictive: Some(true),
        }]);
        assert!(config.validate().is_ok());
    }

    #[test]
    fn test_custom_license_validation_rejects_a_markerless_rule() {
        // No markers would match every license text and relabel the whole report.
        let config = custom_license_config(vec![CustomLicense {
            id: "LicenseRef-acme-internal".to_string(),
            match_all: Vec::new(),
            restrictive: None,
        }]);
        let err = config.validate().unwrap_err().to_string();
        assert!(err.contains("match_all"), "unexpected error: {err}");
    }

    #[test]
    fn test_custom_license_validation_rejects_an_empty_marker() {
        let config = custom_license_config(vec![CustomLicense {
            id: "LicenseRef-acme-internal".to_string(),
            match_all: vec!["ACME CONFIDENTIAL".to_string(), "  ".to_string()],
            restrictive: None,
        }]);
        assert!(config.validate().is_err());
    }

    #[test]
    fn test_custom_license_validation_rejects_a_missing_id() {
        let config = custom_license_config(vec![CustomLicense {
            id: "  ".to_string(),
            match_all: vec!["ACME CONFIDENTIAL".to_string()],
            restrictive: None,
        }]);
        let err = config.validate().unwrap_err().to_string();
        assert!(err.contains("id"), "unexpected error: {err}");
    }

    #[test]
    fn test_custom_license_validation_allows_repeated_ids() {
        // Several wordings of one license share an id; that is the documented way to express OR.
        let config = custom_license_config(vec![
            CustomLicense {
                id: "LicenseRef-acme-internal".to_string(),
                match_all: vec!["ACME CONFIDENTIAL".to_string()],
                restrictive: Some(true),
            },
            CustomLicense {
                id: "LicenseRef-acme-internal".to_string(),
                match_all: vec!["Acme Corp Internal License".to_string()],
                restrictive: Some(true),
            },
        ]);
        assert!(config.validate().is_ok());
    }

    #[test]
    fn test_custom_licenses_parse_from_toml() {
        let toml = r#"
[licenses]
restrictive = ["GPL-3.0"]

[[licenses.custom]]
id = "LicenseRef-acme-internal"
match_all = ["ACME CONFIDENTIAL", "Internal Use Only"]
restrictive = true

[[licenses.custom]]
id = "AGPL-3.0"
match_all = ["Cal.com, Inc."]
"#;
        let config: FeludaConfig = toml::from_str(toml).unwrap();
        assert_eq!(config.licenses.custom.len(), 2);
        assert_eq!(config.licenses.custom[0].id, "LicenseRef-acme-internal");
        assert_eq!(config.licenses.custom[0].match_all.len(), 2);
        assert_eq!(config.licenses.custom[0].restrictive, Some(true));
        // `restrictive` omitted leaves classification to the usual rules.
        assert_eq!(config.licenses.custom[1].restrictive, None);
        assert!(config.validate().is_ok());
    }

    #[test]
    fn test_license_identifier_validation() {
        assert!(LicenseConfig::is_valid_license_identifier("MIT"));
        assert!(LicenseConfig::is_valid_license_identifier("Apache-2.0"));
        assert!(LicenseConfig::is_valid_license_identifier("GPL-3.0+"));
        assert!(LicenseConfig::is_valid_license_identifier(
            "SEE LICENSE IN LICENSE"
        ));
        assert!(LicenseConfig::is_valid_license_identifier("UNLICENSED"));
        assert!(LicenseConfig::is_valid_license_identifier("NOASSERTION"));

        assert!(!LicenseConfig::is_valid_license_identifier(""));
        assert!(!LicenseConfig::is_valid_license_identifier(
            &"x".repeat(101)
        )); // Too long
    }

    #[test]
    fn test_dependency_config_validation_zero_depth() {
        let config = DependencyConfig {
            max_depth: 0,
            concurrency: default_concurrency(),
            ignore: Vec::new(),
        };
        let result = config.validate();
        assert!(result.is_err());
        assert!(result
            .unwrap_err()
            .to_string()
            .contains("must be greater than 0"));
    }

    #[test]
    fn test_dependency_config_validation_excessive_depth() {
        let config = DependencyConfig {
            max_depth: 150,
            concurrency: default_concurrency(),
            ignore: Vec::new(),
        };
        let result = config.validate();
        assert!(result.is_err());
        assert!(result
            .unwrap_err()
            .to_string()
            .contains("must be 100 or less"));
    }

    #[test]
    fn test_dependency_config_validation_high_depth_warning() {
        let config = DependencyConfig {
            max_depth: 75,
            concurrency: default_concurrency(),
            ignore: Vec::new(),
        };
        // Should pass validation but generate a warning
        assert!(config.validate().is_ok());
    }

    #[test]
    fn test_dependency_config_validation_concurrency_bounds() {
        let with_concurrency = |concurrency| DependencyConfig {
            concurrency,
            ..DependencyConfig::default()
        };

        let zero = with_concurrency(0).validate().unwrap_err().to_string();
        assert!(
            zero.contains("concurrency must be greater than 0"),
            "{zero}"
        );

        let excessive = with_concurrency(MAX_CONCURRENCY + 1)
            .validate()
            .unwrap_err()
            .to_string();
        assert!(
            excessive.contains("concurrency must be 64 or less"),
            "{excessive}"
        );

        assert!(with_concurrency(1).validate().is_ok());
        assert!(with_concurrency(MAX_CONCURRENCY).validate().is_ok());
    }

    #[test]
    fn test_dependency_config_validation_valid_depth() {
        let config = DependencyConfig {
            max_depth: 10,
            concurrency: default_concurrency(),
            ignore: Vec::new(),
        };
        assert!(config.validate().is_ok());
    }

    #[test]
    fn test_feluda_config_validation_success() {
        let config = FeludaConfig {
            clearlydefined: ClearlyDefinedConfig::default(),
            osi: OsiConfig::default(),
            maven: MavenConfig::default(),
            conan: ConanConfig::default(),
            sbom: SbomConfig::default(),
            timeouts: TimeoutConfig::default(),
            strict: false,
            licenses: LicenseConfig {
                restrictive: vec!["MIT".to_string(), "GPL-3.0".to_string()],
                ignore: Vec::new(),
                custom: Vec::new(),
            },
            dependencies: DependencyConfig {
                max_depth: 10,
                concurrency: default_concurrency(),
                ignore: Vec::new(),
            },
        };
        assert!(config.validate().is_ok());
    }

    #[test]
    fn test_feluda_config_validation_license_failure() {
        let config = FeludaConfig {
            clearlydefined: ClearlyDefinedConfig::default(),
            osi: OsiConfig::default(),
            maven: MavenConfig::default(),
            conan: ConanConfig::default(),
            sbom: SbomConfig::default(),
            timeouts: TimeoutConfig::default(),
            strict: false,
            licenses: LicenseConfig {
                restrictive: vec!["".to_string()], // Invalid empty license
                ignore: Vec::new(),
                custom: Vec::new(),
            },
            dependencies: DependencyConfig {
                max_depth: 10,
                concurrency: default_concurrency(),
                ignore: Vec::new(),
            },
        };
        let result = config.validate();
        assert!(result.is_err());
        assert!(result
            .unwrap_err()
            .to_string()
            .contains("Empty license string"));
    }

    #[test]
    fn test_feluda_config_validation_dependency_failure() {
        let config = FeludaConfig {
            clearlydefined: ClearlyDefinedConfig::default(),
            osi: OsiConfig::default(),
            maven: MavenConfig::default(),
            conan: ConanConfig::default(),
            sbom: SbomConfig::default(),
            timeouts: TimeoutConfig::default(),
            strict: false,
            licenses: LicenseConfig {
                restrictive: vec!["MIT".to_string()],
                ignore: Vec::new(),
                custom: Vec::new(),
            },
            dependencies: DependencyConfig {
                max_depth: 0,
                concurrency: default_concurrency(),
                ignore: Vec::new(),
            }, // Invalid zero depth
        };
        let result = config.validate();
        assert!(result.is_err());
        assert!(result
            .unwrap_err()
            .to_string()
            .contains("must be greater than 0"));
    }

    #[test]
    fn test_load_config_validation_integration() {
        temp_env::with_var("FELUDA_LICENSES_RESTRICTIVE", None::<&str>, || {
            let dir = tempfile::tempdir().unwrap();
            std::env::set_current_dir(dir.path()).unwrap();

            fs::write(
                ".feluda.toml",
                r#"[licenses]
restrictive = ["MIT", "GPL-3.0"]

[dependencies]
max_depth = 15"#,
            )
            .unwrap();

            // Should pass validation
            let config = load_config().unwrap();
            assert_eq!(config.licenses.restrictive.len(), 2);
            assert_eq!(config.dependencies.max_depth, 15);
        });
    }

    #[test]
    fn test_load_config_validation_failure() {
        temp_env::with_var("FELUDA_LICENSES_RESTRICTIVE", None::<&str>, || {
            let dir = tempfile::tempdir().unwrap();
            std::env::set_current_dir(dir.path()).unwrap();

            fs::write(
                ".feluda.toml",
                r#"[licenses]
restrictive = ["MIT", ""]

[dependencies]
max_depth = 5"#,
            )
            .unwrap();

            // Should fail validation due to empty license string
            let result = load_config();
            assert!(result.is_err());
            assert!(result
                .unwrap_err()
                .to_string()
                .contains("Empty license string"));
        });
    }

    #[test]
    fn test_load_config_correct_env_var() {
        temp_env::with_var(
            "FELUDA_LICENSES_RESTRICTIVE",
            Some(r#"["CUSTOM-LICENSE"]"#),
            || {
                let dir = tempfile::tempdir().unwrap();
                std::env::set_current_dir(dir.path()).unwrap();

                let config = load_config().unwrap();
                assert_eq!(config.licenses.restrictive.len(), 1);
                assert!(config
                    .licenses
                    .restrictive
                    .contains(&"CUSTOM-LICENSE".to_string()));
            },
        );
    }

    // Tests for ignore licenses functionality
    #[test]
    fn test_toml_config_with_ignore() {
        temp_env::with_var("FELUDA_LICENSES_IGNORE", None::<&str>, || {
            let dir = setup();
            std::env::set_current_dir(dir.path()).unwrap();

            fs::write(
                ".feluda.toml",
                r#"[licenses]
restrictive = ["GPL-3.0"]
ignore = ["MIT", "Apache-2.0"]"#,
            )
            .unwrap();

            let config = load_config().unwrap();
            assert_eq!(config.licenses.ignore.len(), 2);
            assert!(config.licenses.ignore.contains(&"MIT".to_string()));
            assert!(config.licenses.ignore.contains(&"Apache-2.0".to_string()));
        });
    }

    #[test]
    fn test_env_config_with_ignore() {
        temp_env::with_var(
            "FELUDA_LICENSES_IGNORE",
            Some(r#"["MIT","BSD-3-Clause"]"#),
            || {
                let dir = setup();
                std::env::set_current_dir(dir.path()).unwrap();

                let config = load_config().unwrap();
                assert_eq!(config.licenses.ignore.len(), 2);
                assert!(config.licenses.ignore.contains(&"MIT".to_string()));
                assert!(config.licenses.ignore.contains(&"BSD-3-Clause".to_string()));
            },
        );
    }

    #[test]
    fn test_env_ignore_overrides_toml() {
        temp_env::with_var("FELUDA_LICENSES_IGNORE", Some(r#"["ENV-IGNORE"]"#), || {
            let dir = setup();
            std::env::set_current_dir(dir.path()).unwrap();

            fs::write(
                ".feluda.toml",
                r#"[licenses]
ignore = ["TOML-IGNORE-1", "TOML-IGNORE-2"]"#,
            )
            .unwrap();

            let config = load_config().unwrap();
            assert_eq!(config.licenses.ignore.len(), 1);
            assert!(config.licenses.ignore.contains(&"ENV-IGNORE".to_string()));
        });
    }

    #[test]
    fn test_empty_ignore_list() {
        temp_env::with_var("FELUDA_LICENSES_IGNORE", None::<&str>, || {
            let dir = tempfile::tempdir().unwrap();
            std::env::set_current_dir(dir.path()).unwrap();

            fs::write(
                ".feluda.toml",
                r#"[licenses]
ignore = []"#,
            )
            .unwrap();

            let config = load_config().unwrap();
            assert_eq!(config.licenses.ignore.len(), 0);
        });
    }

    #[test]
    fn test_license_config_validation_ignore_empty_license() {
        let config = LicenseConfig {
            restrictive: vec!["GPL-3.0".to_string()],
            ignore: vec!["MIT".to_string(), "".to_string(), "Apache-2.0".to_string()],
            custom: Vec::new(),
        };
        let result = config.validate();
        assert!(result.is_err());
        assert!(result
            .unwrap_err()
            .to_string()
            .contains("Empty license string"));
    }

    #[test]
    fn test_license_config_validation_ignore_duplicate_licenses() {
        let config = LicenseConfig {
            restrictive: vec!["GPL-3.0".to_string()],
            ignore: vec![
                "MIT".to_string(),
                "Apache-2.0".to_string(),
                "MIT".to_string(),
            ],
            custom: Vec::new(),
        };
        let result = config.validate();
        assert!(result.is_err());
        let error_msg = result.unwrap_err().to_string();
        assert!(error_msg.contains("Duplicate licenses"));
        assert!(error_msg.contains("ignore list"));
    }

    #[test]
    fn test_license_config_validation_ignore_overlap_with_restrictive() {
        let config = LicenseConfig {
            restrictive: vec!["GPL-3.0".to_string(), "MIT".to_string()],
            ignore: vec!["MIT".to_string(), "Apache-2.0".to_string()],
            custom: Vec::new(),
        };
        // Should pass validation but generate a warning
        assert!(config.validate().is_ok());
    }

    #[test]
    fn test_license_config_with_all_fields() {
        let config = LicenseConfig {
            restrictive: vec!["GPL-3.0".to_string(), "AGPL-3.0".to_string()],
            ignore: vec!["MIT".to_string(), "Apache-2.0".to_string()],
            custom: Vec::new(),
        };
        assert!(config.validate().is_ok());
        assert_eq!(config.restrictive.len(), 2);
        assert_eq!(config.ignore.len(), 2);
    }

    #[test]
    fn test_load_config_toml_with_comments() {
        temp_env::with_var("FELUDA_LICENSES_IGNORE", None::<&str>, || {
            let dir = tempfile::tempdir().unwrap();
            std::env::set_current_dir(dir.path()).unwrap();

            fs::write(
                ".feluda.toml",
                r#"# Feluda configuration file
[licenses]
# List of restrictive licenses
restrictive = ["GPL-3.0"]
# Licenses to ignore
ignore = [
    "MIT",          # MIT License
    "Apache-2.0",   # Apache License
]"#,
            )
            .unwrap();

            let config = load_config().unwrap();
            assert_eq!(config.licenses.restrictive.len(), 1);
            assert_eq!(config.licenses.ignore.len(), 2);
            assert!(config.licenses.ignore.contains(&"MIT".to_string()));
            assert!(config.licenses.ignore.contains(&"Apache-2.0".to_string()));
        });
    }

    #[test]
    fn test_default_ignore_list_is_empty() {
        let config = FeludaConfig::default();
        assert!(config.licenses.ignore.is_empty());
    }

    #[test]
    fn test_load_config_ignore_serde() {
        let config = LicenseConfig {
            restrictive: vec!["GPL-3.0".to_string()],
            ignore: vec!["MIT".to_string(), "Apache-2.0".to_string()],
            custom: Vec::new(),
        };

        let json = serde_json::to_string(&config).unwrap();
        assert!(json.contains("MIT"));
        assert!(json.contains("Apache-2.0"));

        let deserialized: LicenseConfig = serde_json::from_str(&json).unwrap();
        assert_eq!(deserialized.ignore.len(), 2);
        assert!(deserialized.ignore.contains(&"MIT".to_string()));
    }

    // Tests for dependency ignore functionality
    #[test]
    fn test_dependency_config_ignore_basic() {
        let config = DependencyConfig {
            max_depth: 10,
            concurrency: default_concurrency(),
            ignore: vec![IgnoreDependency {
                name: "lodash".to_string(),
                version: "4.17.21".to_string(),
                reason: "Test reason".to_string(),
            }],
        };
        assert!(config.should_ignore_dependency("lodash", Some("4.17.21")));
        assert!(!config.should_ignore_dependency("lodash", Some("4.17.20")));
        assert!(!config.should_ignore_dependency("underscore", Some("4.17.21")));
    }

    #[test]
    fn test_dependency_config_ignore_all_versions() {
        let config = DependencyConfig {
            max_depth: 10,
            concurrency: default_concurrency(),
            ignore: vec![IgnoreDependency {
                name: "lodash".to_string(),
                version: "".to_string(),
                reason: "Ignore all versions".to_string(),
            }],
        };
        assert!(config.should_ignore_dependency("lodash", Some("4.17.21")));
        assert!(config.should_ignore_dependency("lodash", Some("4.17.20")));
        assert!(config.should_ignore_dependency("lodash", None));
        assert!(!config.should_ignore_dependency("underscore", Some("1.0.0")));
    }

    #[test]
    fn test_dependency_config_should_ignore_dependency_multiple() {
        let config = DependencyConfig {
            max_depth: 10,
            concurrency: default_concurrency(),
            ignore: vec![
                IgnoreDependency {
                    name: "lodash".to_string(),
                    version: "4.17.21".to_string(),
                    reason: "Specific version".to_string(),
                },
                IgnoreDependency {
                    name: "underscore".to_string(),
                    version: "".to_string(),
                    reason: "All versions".to_string(),
                },
            ],
        };
        assert!(config.should_ignore_dependency("lodash", Some("4.17.21")));
        assert!(!config.should_ignore_dependency("lodash", Some("4.17.20")));
        assert!(config.should_ignore_dependency("underscore", Some("1.0.0")));
        assert!(config.should_ignore_dependency("underscore", None));
    }

    #[test]
    fn test_dependency_config_validation_empty_ignore() {
        let config = DependencyConfig {
            max_depth: 10,
            concurrency: default_concurrency(),
            ignore: Vec::new(),
        };
        assert!(config.validate().is_ok());
    }

    #[test]
    fn test_dependency_config_validation_empty_name() {
        let config = DependencyConfig {
            max_depth: 10,
            concurrency: default_concurrency(),
            ignore: vec![IgnoreDependency {
                name: "".to_string(),
                version: "1.0.0".to_string(),
                reason: "Test".to_string(),
            }],
        };
        let result = config.validate();
        assert!(result.is_err());
        assert!(result
            .unwrap_err()
            .to_string()
            .contains("Empty dependency name"));
    }

    #[test]
    fn test_dependency_config_validation_duplicate_dependencies() {
        let config = DependencyConfig {
            max_depth: 10,
            concurrency: default_concurrency(),
            ignore: vec![
                IgnoreDependency {
                    name: "lodash".to_string(),
                    version: "4.17.21".to_string(),
                    reason: "First".to_string(),
                },
                IgnoreDependency {
                    name: "lodash".to_string(),
                    version: "4.17.21".to_string(),
                    reason: "Second".to_string(),
                },
            ],
        };
        let result = config.validate();
        assert!(result.is_err());
        assert!(result
            .unwrap_err()
            .to_string()
            .contains("Duplicate dependencies"));
    }

    #[test]
    fn test_dependency_config_validation_no_reason_warning() {
        let config = DependencyConfig {
            max_depth: 10,
            concurrency: default_concurrency(),
            ignore: vec![IgnoreDependency {
                name: "lodash".to_string(),
                version: "4.17.21".to_string(),
                reason: "".to_string(),
            }],
        };
        // Should pass validation but generate a warning
        assert!(config.validate().is_ok());
    }

    #[test]
    fn test_toml_config_with_dependency_ignore() {
        temp_env::with_var("FELUDA_LICENSES_RESTRICTIVE", None::<&str>, || {
            let dir = tempfile::tempdir().unwrap();
            std::env::set_current_dir(dir.path()).unwrap();

            fs::write(
                ".feluda.toml",
                r#"[licenses]
restrictive = ["GPL-3.0"]

[[dependencies.ignore]]
name = "lodash"
version = "4.17.21"
reason = "Dependency within same repo"

[[dependencies.ignore]]
name = "underscore"
version = ""
reason = "All versions ignored"
"#,
            )
            .unwrap();

            let config = load_config().unwrap();
            assert_eq!(config.dependencies.ignore.len(), 2);
            assert!(config
                .dependencies
                .should_ignore_dependency("lodash", Some("4.17.21")));
            assert!(!config
                .dependencies
                .should_ignore_dependency("lodash", Some("4.17.20")));
            assert!(config
                .dependencies
                .should_ignore_dependency("underscore", Some("1.0.0")));
        });
    }

    #[test]
    fn test_feluda_config_with_dependency_ignore() {
        let config = FeludaConfig {
            clearlydefined: ClearlyDefinedConfig::default(),
            osi: OsiConfig::default(),
            maven: MavenConfig::default(),
            conan: ConanConfig::default(),
            sbom: SbomConfig::default(),
            timeouts: TimeoutConfig::default(),
            strict: false,
            licenses: LicenseConfig {
                restrictive: vec!["GPL-3.0".to_string()],
                ignore: Vec::new(),
                custom: Vec::new(),
            },
            dependencies: DependencyConfig {
                max_depth: 10,
                concurrency: default_concurrency(),
                ignore: vec![IgnoreDependency {
                    name: "lodash".to_string(),
                    version: "4.17.21".to_string(),
                    reason: "Test".to_string(),
                }],
            },
        };
        assert!(config.validate().is_ok());
        assert!(config
            .dependencies
            .should_ignore_dependency("lodash", Some("4.17.21")));
    }

    #[test]
    fn test_dependency_ignore_serialization() {
        let dep = IgnoreDependency {
            name: "lodash".to_string(),
            version: "4.17.21".to_string(),
            reason: "Test reason".to_string(),
        };

        let json = serde_json::to_string(&dep).unwrap();
        assert!(json.contains("lodash"));
        assert!(json.contains("4.17.21"));
        assert!(json.contains("Test reason"));

        let deserialized: IgnoreDependency = serde_json::from_str(&json).unwrap();
        assert_eq!(deserialized.name, "lodash");
        assert_eq!(deserialized.version, "4.17.21");
        assert_eq!(deserialized.reason, "Test reason");
    }

    #[test]
    fn test_default_dependency_config() {
        let config = DependencyConfig::default();
        assert_eq!(config.max_depth, 10);
        assert!(config.ignore.is_empty());
    }

    #[test]
    fn test_dependency_ignore_empty_version_field() {
        let config = DependencyConfig {
            max_depth: 10,
            concurrency: default_concurrency(),
            ignore: vec![
                IgnoreDependency {
                    name: "package1".to_string(),
                    version: "".to_string(),
                    reason: "Ignore all versions".to_string(),
                },
                IgnoreDependency {
                    name: "package2".to_string(),
                    version: "1.0.0".to_string(),
                    reason: "Ignore specific version".to_string(),
                },
            ],
        };

        assert!(config.should_ignore_dependency("package1", Some("any-version")));
        assert!(config.should_ignore_dependency("package1", None));
        assert!(config.should_ignore_dependency("package2", Some("1.0.0")));
        assert!(!config.should_ignore_dependency("package2", Some("2.0.0")));
    }
}
