//! Core license analysis functionality and types

use crate::spdx;
use ignore::WalkBuilder;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::HashMap;
use std::fs;
use std::fs::File;
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::LazyLock;
use std::sync::OnceLock;
use toml::Value as TomlValue;

use crate::cache;
use crate::cli;
use crate::config;
use crate::debug::{log, log_debug, log_error, FeludaResult, LogLevel};
use crate::purl::{Ecosystem, Qualifiers};

static GITHUB_TOKEN: OnceLock<Option<String>> = OnceLock::new();

/// Set the GitHub API token for authenticated requests
pub fn set_github_token(token: Option<String>) {
    let _ = GITHUB_TOKEN.set(token);
}

/// Get the GitHub API token if set
pub fn get_github_token() -> Option<&'static str> {
    GITHUB_TOKEN.get().and_then(|t| t.as_deref())
}

/// License compatibility enum
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum LicenseCompatibility {
    Compatible,
    Incompatible,
    Unknown,
}

impl std::fmt::Display for LicenseCompatibility {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Compatible => write!(f, "Compatible"),
            Self::Incompatible => write!(f, "Incompatible"),
            Self::Unknown => write!(f, "Unknown"),
        }
    }
}

/// Structure for deserializing license compatibility matrix from TOML
#[derive(Deserialize, Debug, Clone)]
struct LicenseCompatibilityMatrix {
    #[serde(rename = "MIT")]
    mit: Option<LicenseEntry>,
    #[serde(rename = "Apache-2_0")]
    apache_2_0: Option<LicenseEntry>,
    #[serde(rename = "GPL-3_0")]
    gpl_3_0: Option<LicenseEntry>,
    #[serde(rename = "GPL-2_0")]
    gpl_2_0: Option<LicenseEntry>,
    #[serde(rename = "AGPL-3_0")]
    agpl_3_0: Option<LicenseEntry>,
    #[serde(rename = "LGPL-3_0")]
    lgpl_3_0: Option<LicenseEntry>,
    #[serde(rename = "LGPL-2_1")]
    lgpl_2_1: Option<LicenseEntry>,
    #[serde(rename = "LGPL-2_0")]
    lgpl_2_0: Option<LicenseEntry>,
    #[serde(rename = "MPL-2_0")]
    mpl_2_0: Option<LicenseEntry>,
    #[serde(rename = "BSD-3-Clause")]
    bsd_3_clause: Option<LicenseEntry>,
    #[serde(rename = "BSD-2-Clause")]
    bsd_2_clause: Option<LicenseEntry>,
    #[serde(rename = "ISC")]
    isc: Option<LicenseEntry>,
    #[serde(rename = "_0BSD")]
    bsd_0: Option<LicenseEntry>,
    #[serde(rename = "Unlicense")]
    unlicense: Option<LicenseEntry>,
    #[serde(rename = "WTFPL")]
    wtfpl: Option<LicenseEntry>,
}

#[derive(Deserialize, Debug, Clone)]
struct LicenseEntry {
    compatible_with: Vec<String>,
}

/// Static cache for the compatibility matrix
#[cfg(not(test))]
static COMPATIBILITY_MATRIX: OnceLock<HashMap<String, Vec<String>>> = OnceLock::new();

/// OSI license status
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum OsiStatus {
    Approved,
    NotApproved,
    Unknown,
}

impl std::fmt::Display for OsiStatus {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Approved => write!(f, "approved"),
            Self::NotApproved => write!(f, "not-approved"),
            Self::Unknown => write!(f, "unknown"),
        }
    }
}

/// OSI license information
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct OsiLicenseInfo {
    pub id: String,
    pub name: String,
    pub status: OsiStatus,
}

/// License Info of dependencies
///
/// Serialization is written by hand rather than derived because `purl` is a derived field: it is
/// computed from the ecosystem, name and version so it can never drift out of step with them.
#[derive(Debug, Clone)]
pub struct LicenseInfo {
    pub name: String,            // The name of the software or library
    pub version: String,         // The version of the software or library
    pub license: Option<String>, // An optional field that contains the license type (e.g., MIT, Apache 2.0)
    /// The registry's own wording ("Apache License, Version 2.0"), kept when `license` was rewritten
    /// from it to an SPDX expression by `normalize_findings`. `None` when nothing was rewritten.
    pub stated_license: Option<String>,
    pub is_restrictive: bool, // A boolean indicating whether the license is restrictive or not
    pub compatibility: LicenseCompatibility, // Compatibility with project license
    pub osi_status: OsiStatus, // OSI approval status
    pub ecosystem: Ecosystem, // The packaging ecosystem the package was resolved from
    pub sub_project: Option<String>, // Workspace member that brought in this dependency (None for non-monorepos)
    pub qualifiers: Qualifiers, // PURL qualifiers (arch, distro, ...): written out, never compared
}

impl Serialize for LicenseInfo {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        use serde::ser::SerializeStruct;

        let purl = self.purl();
        let mut len = 7;
        if purl.is_some() {
            len += 1;
        }
        if self.sub_project.is_some() {
            len += 1;
        }
        if self.stated_license.is_some() {
            len += 1;
        }

        let mut state = serializer.serialize_struct("LicenseInfo", len)?;
        state.serialize_field("name", &self.name)?;
        state.serialize_field("version", &self.version)?;
        state.serialize_field("license", &self.license)?;
        if let Some(ref stated_license) = self.stated_license {
            state.serialize_field("stated_license", stated_license)?;
        }
        state.serialize_field("is_restrictive", &self.is_restrictive)?;
        state.serialize_field("compatibility", &self.compatibility)?;
        state.serialize_field("osi_status", &self.osi_status)?;
        state.serialize_field("ecosystem", &self.ecosystem)?;
        if let Some(ref purl) = purl {
            state.serialize_field("purl", purl)?;
        }
        if let Some(ref sub_project) = self.sub_project {
            state.serialize_field("sub_project", sub_project)?;
        }
        state.end()
    }
}

impl LicenseInfo {
    pub fn get_license(&self) -> String {
        match &self.license {
            Some(license_name) => String::from(license_name),
            None => String::from("No License"),
        }
    }

    pub fn name(&self) -> &str {
        &self.name
    }

    pub fn version(&self) -> &str {
        &self.version
    }

    pub fn is_restrictive(&self) -> &bool {
        &self.is_restrictive
    }

    pub fn compatibility(&self) -> &LicenseCompatibility {
        &self.compatibility
    }

    pub fn osi_status(&self) -> &OsiStatus {
        &self.osi_status
    }

    pub fn sub_project(&self) -> Option<&str> {
        self.sub_project.as_deref()
    }

    /// The package's PURL, the coordinate that identifies it across ecosystems, with whatever
    /// qualifiers its source recorded.
    ///
    /// `None` only when the name is empty, which no analyzer should produce.
    pub fn purl(&self) -> Option<String> {
        self.ecosystem
            .purl_with(&self.name, &self.version, &self.qualifiers)
    }

    #[allow(dead_code)]
    pub fn osi_info(&self) -> Option<OsiLicenseInfo> {
        self.license.as_ref().map(|license| OsiLicenseInfo {
            id: license.clone(),
            name: license.clone(),
            status: self.osi_status,
        })
    }
}

/// License Info structure for GitHub API data
#[derive(Debug, Clone, serde::Deserialize, serde::Serialize)]
pub struct License {
    pub title: String,            // The full name of the license
    pub spdx_id: String,          // The SPDX identifier for the license
    pub permissions: Vec<String>, // A list of permissions granted by the license
    pub conditions: Vec<String>,  // A list of conditions that must be met under the license
    pub limitations: Vec<String>, // A list of limitations imposed by the license
}

/// Fetch license data from GitHub's official Licenses API
/// Attempts to load from cache first, falls back to GitHub API if cache miss or stale
pub fn fetch_licenses_from_github() -> FeludaResult<HashMap<String, License>> {
    log(LogLevel::Info, "Fetching licenses from GitHub Licenses API");

    match cache::load_github_licenses_from_cache() {
        Ok(Some(cached_licenses)) => {
            log(
                LogLevel::Info,
                &format!("Using cached licenses ({})", cached_licenses.len()),
            );
            return Ok(cached_licenses);
        }
        Ok(None) => {
            log(LogLevel::Info, "Cache miss or stale, fetching from GitHub");
        }
        Err(e) => {
            log(
                LogLevel::Warn,
                &format!("Cache read error: {e}, fetching from GitHub"),
            );
        }
    }

    let licenses_map = cli::with_spinner("Fetching licenses from GitHub API", |indicator| {
        let rt = match tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
        {
            Ok(rt) => rt,
            Err(err) => {
                log_error("Failed to create tokio runtime", &err);
                return HashMap::new();
            }
        };

        rt.block_on(fetch_licenses_concurrent(indicator))
    });

    if !licenses_map.is_empty() {
        if let Err(e) = cache::save_github_licenses_to_cache(&licenses_map) {
            log(LogLevel::Warn, &format!("Failed to save cache: {e}"));
        }
    } else {
        log(
            LogLevel::Warn,
            "No licenses fetched from GitHub API, cache not saved",
        );
    }

    Ok(licenses_map)
}

/// Async helper function for concurrent license fetching with rate limiting
async fn fetch_licenses_concurrent(
    indicator: &crate::cli::LoadingIndicator,
) -> HashMap<String, License> {
    let mut licenses_map = HashMap::new();

    // Create async HTTP client with optional authentication
    let mut client_builder = crate::http_stats::async_client_builder();

    if let Some(token) = get_github_token() {
        log(
            LogLevel::Info,
            "Using authenticated GitHub API requests (higher rate limits)",
        );
        let mut headers = reqwest::header::HeaderMap::new();
        headers.insert(
            reqwest::header::AUTHORIZATION,
            format!("Bearer {token}")
                .parse()
                .expect("Invalid token format"),
        );
        client_builder = client_builder.default_headers(headers);
    }

    let client = match client_builder.build() {
        Ok(client) => client,
        Err(err) => {
            log_error("Failed to create HTTP client", &err);
            return licenses_map;
        }
    };

    indicator.update_progress("fetching license list");

    // First, get the list of available licenses
    let licenses_list_url = "https://api.github.com/licenses";
    let response = match crate::http_stats::send_async(licenses_list_url, || {
        client.get(licenses_list_url).send()
    })
    .await
    {
        Ok(response) => response,
        Err(err) => {
            log_error("Failed to fetch licenses list from GitHub API", &err);
            return licenses_map;
        }
    };

    if !response.status().is_success() {
        log(
            LogLevel::Error,
            &format!("GitHub API returned error status: {}", response.status()),
        );
        return licenses_map;
    }

    let licenses_list: Vec<serde_json::Value> = match response.json().await {
        Ok(list) => list,
        Err(err) => {
            log_error("Failed to parse licenses list JSON", &err);
            return licenses_map;
        }
    };

    let total_licenses = licenses_list.len();
    indicator.update_progress(&format!("found {total_licenses} licenses"));

    let client = Arc::new(client);

    let license_keys: Vec<String> = licenses_list
        .iter()
        .filter_map(|license_info| {
            license_info
                .get("key")
                .and_then(|k| k.as_str())
                .map(|s| s.to_string())
        })
        .collect();

    // H2 multiplexes all requests over a single connection; no throttling needed for ~13 licenses
    let mut join_set = tokio::task::JoinSet::new();

    for license_key in license_keys {
        let client = Arc::clone(&client);

        join_set.spawn(async move {
            log(
                LogLevel::Info,
                &format!("Fetching detailed license info: {license_key}"),
            );

            let license_url = format!("https://api.github.com/licenses/{license_key}");

            match crate::http_stats::send_async(&license_url, || client.get(&license_url).send())
                .await
            {
                Ok(license_response) => {
                    if license_response.status().is_success() {
                        match license_response.json::<serde_json::Value>().await {
                            Ok(license_data) => {
                                // Extract the license information we need
                                let title = license_data
                                    .get("name")
                                    .and_then(|n| n.as_str())
                                    .unwrap_or(&license_key)
                                    .to_string();

                                let spdx_id = license_data
                                    .get("spdx_id")
                                    .and_then(|s| s.as_str())
                                    .unwrap_or(&license_key)
                                    .to_string();

                                let permissions = license_data
                                    .get("permissions")
                                    .and_then(|p| p.as_array())
                                    .map(|arr| {
                                        arr.iter()
                                            .filter_map(|v| v.as_str())
                                            .map(String::from)
                                            .collect()
                                    })
                                    .unwrap_or_default();

                                let conditions = license_data
                                    .get("conditions")
                                    .and_then(|c| c.as_array())
                                    .map(|arr| {
                                        arr.iter()
                                            .filter_map(|v| v.as_str())
                                            .map(String::from)
                                            .collect()
                                    })
                                    .unwrap_or_default();

                                let limitations = license_data
                                    .get("limitations")
                                    .and_then(|l| l.as_array())
                                    .map(|arr| {
                                        arr.iter()
                                            .filter_map(|v| v.as_str())
                                            .map(String::from)
                                            .collect()
                                    })
                                    .unwrap_or_default();

                                let license = License {
                                    title,
                                    spdx_id,
                                    permissions,
                                    conditions,
                                    limitations,
                                };

                                // Use the SPDX ID as the key for consistency
                                let key_to_use = license_data
                                    .get("spdx_id")
                                    .and_then(|s| s.as_str())
                                    .unwrap_or(&license_key);

                                log(
                                    LogLevel::Info,
                                    &format!("Successfully processed license: {key_to_use}"),
                                );

                                Some((key_to_use.to_string(), license))
                            }
                            Err(err) => {
                                log_error(
                                    &format!("Failed to parse license JSON for {license_key}"),
                                    &err,
                                );
                                None
                            }
                        }
                    } else {
                        log(
                            LogLevel::Error,
                            &format!(
                                "Failed to fetch license {}: HTTP {}",
                                license_key,
                                license_response.status()
                            ),
                        );
                        None
                    }
                }
                Err(err) => {
                    log_error(
                        &format!("Failed to fetch license details for {license_key}"),
                        &err,
                    );
                    None
                }
            }
        });
    }

    let mut license_count = 0;
    while let Some(result) = join_set.join_next().await {
        match result {
            Ok(Some((key, license))) => {
                licenses_map.insert(key, license);
                license_count += 1;
            }
            Ok(None) => {}
            Err(e) => log(
                LogLevel::Error,
                &format!("License fetch task panicked: {e}"),
            ),
        }
        indicator.update_progress(&format!("fetched {license_count}/{total_licenses}"));
    }

    log(
        LogLevel::Info,
        &format!("Fetched {license_count} licenses from GitHub API"),
    );

    licenses_map
}

const BUILTIN_OSI_LICENSE_IDS: &[&str] = &[
    "MIT",
    "Apache-2.0",
    "BSD-3-Clause",
    "BSD-2-Clause",
    "GPL-3.0",
    "GPL-2.0",
    "LGPL-3.0",
    "LGPL-2.1",
    "LGPL-2.0",
    "MPL-2.0",
    "ISC",
    "0BSD",
];

/// Static cache for OSI approved licenses
static OSI_LICENSES: OnceLock<HashMap<String, OsiStatus>> = OnceLock::new();

fn builtin_osi_licenses() -> HashMap<String, OsiStatus> {
    with_builtin_osi_licenses(HashMap::new())
}

fn with_builtin_osi_licenses(
    mut licenses: HashMap<String, OsiStatus>,
) -> HashMap<String, OsiStatus> {
    for id in BUILTIN_OSI_LICENSE_IDS {
        licenses.insert((*id).to_string(), OsiStatus::Approved);
    }
    licenses
}

/// Load OSI approved licenses from cache or refresh them from the official API.
pub fn fetch_osi_licenses() -> HashMap<String, OsiStatus> {
    let stale = match cache::load_osi_licenses_from_cache() {
        Ok(Some(cache::CacheLookup::Fresh(licenses))) => {
            log(
                LogLevel::Info,
                &format!("Using cached OSI licenses ({})", licenses.len()),
            );
            return with_builtin_osi_licenses(licenses);
        }
        Ok(Some(cache::CacheLookup::Stale { data, timestamp })) => Some((data, timestamp)),
        Ok(None) => None,
        Err(err) => {
            log(
                LogLevel::Warn,
                &format!("OSI cache read error: {err}, fetching from API"),
            );
            None
        }
    };

    match cli::with_spinner("Fetching OSI license data", |_| {
        fetch_osi_licenses_from_api()
    }) {
        Ok(licenses) => {
            let licenses = with_builtin_osi_licenses(licenses);
            if let Err(err) = cache::save_osi_licenses_to_cache(&licenses) {
                log(
                    LogLevel::Warn,
                    &format!("Failed to save OSI license cache: {err}"),
                );
            }
            licenses
        }
        Err(err) => {
            // Either way the next attempt waits six hours, so a host that never answers costs one
            // timeout per window rather than one per run. A timestamp of 0 marks the built-in
            // list as never fetched, which is also how a later failure tells the two apart.
            let (licenses, timestamp) = match stale {
                Some((licenses, timestamp)) if timestamp != 0 => {
                    eprintln!(
                        "⚠️ Could not refresh OSI license data ({err}); using the stale cache, so some OSI statuses may be outdated or Unknown."
                    );
                    (with_builtin_osi_licenses(licenses), timestamp)
                }
                _ => {
                    eprintln!(
                        "⚠️ Could not load OSI license data ({err}); using the built-in list, so some OSI statuses may read Unknown."
                    );
                    (builtin_osi_licenses(), 0)
                }
            };
            if let Err(cache_err) = cache::defer_osi_refresh(&licenses, timestamp) {
                log(
                    LogLevel::Warn,
                    &format!("Failed to defer the next OSI refresh: {cache_err}"),
                );
            }
            licenses
        }
    }
}

/// Fetch OSI approved licenses from the configured API (single request, no async needed).
fn fetch_osi_licenses_from_api() -> FeludaResult<HashMap<String, OsiStatus>> {
    log(LogLevel::Info, "Fetching OSI approved licenses");
    let endpoint = config::load_config()?.osi.endpoint;
    let client = crate::http_stats::client_builder().build()?;
    let response =
        crate::http_stats::send(&endpoint, || client.get(&endpoint).send())?.error_for_status()?;
    let osi_licenses: Vec<serde_json::Value> = response.json()?;
    let total_licenses = osi_licenses.len();
    let osi_map = osi_approved_from_api(&osi_licenses);

    if osi_map.is_empty() {
        return Err(crate::debug::FeludaError::InvalidData(
            "OSI API returned no approved licenses".to_string(),
        ));
    }

    log(
        LogLevel::Info,
        &format!("Fetched {total_licenses} OSI approved licenses"),
    );
    Ok(osi_map)
}

/// The licenses in an OSI API answer, keyed by SPDX id. The API's own `id` is a slug
/// (`apache-2-0`), so it is used only for an entry without an SPDX id.
///
/// Every entry is an OSI approved license, superseded and voluntarily retired ones included. The
/// entries' `approved` flag is not that: it is `true` only for licenses approved since 2025 and
/// `false` for MIT, Apache-2.0 and EPL-2.0 alike (119 of 126 entries in October 2026), so it is
/// not read.
fn osi_approved_from_api(licenses: &[serde_json::Value]) -> HashMap<String, OsiStatus> {
    licenses
        .iter()
        .filter_map(|license| {
            ["spdx_id", "id"].iter().find_map(|key| {
                license
                    .get(*key)
                    .and_then(|v| v.as_str())
                    .filter(|id| !id.is_empty())
            })
        })
        .map(|id| (id.to_string(), OsiStatus::Approved))
        .collect()
}

/// Get the OSI licenses map, loading it if not already cached
fn get_osi_licenses() -> &'static HashMap<String, OsiStatus> {
    OSI_LICENSES.get_or_init(|| {
        if cfg!(test) {
            builtin_osi_licenses()
        } else {
            fetch_osi_licenses()
        }
    })
}

/// Check OSI approval status for a license ID (single, non-compound).
fn get_osi_status_single(license_id: &str) -> OsiStatus {
    let normalized_id = normalize_license_id(license_id);
    let osi_licenses = get_osi_licenses();

    if let Some(status) = osi_licenses.get(&normalized_id) {
        return *status;
    }

    // The table lists a license once, under its bare id or under the `-only` one.
    let base = spdx::base_id(&normalized_id);
    for key in [base.to_string(), format!("{base}-only")] {
        if let Some(status) = osi_licenses.get(&key) {
            return *status;
        }
    }

    if let Some(status) = osi_licenses.get(license_id) {
        return *status;
    }

    match normalized_id.as_str() {
        "No License" => OsiStatus::NotApproved,
        _ => OsiStatus::Unknown,
    }
}

/// Check OSI approval status for a license string, which may be a compound SPDX expression.
pub fn get_osi_status(license_id: &str) -> OsiStatus {
    if spdx::is_compound(license_id) {
        let expr = spdx::parse(license_id);
        return spdx::expression_osi_status(&expr, &get_osi_status_single);
    }
    get_osi_status_single(license_id)
}

/// Check if a single (non-compound) license ID is restrictive.
fn is_single_license_restrictive(
    license_str: &str,
    known_licenses: &HashMap<String, License>,
    config: &config::FeludaConfig,
    strict: bool,
) -> bool {
    // A user-defined definition that declares `restrictive` wins over both the registry and the
    // `restrictive` list. Declaring one is how a project tells Feluda how to classify a license it
    // does not know, or gets wrong, so the explicit answer has to beat the inferred ones (#21).
    if let Some(declared) = custom_license_restrictiveness(license_str, config) {
        log(
            LogLevel::Info,
            &format!(
                "License {license_str} restrictiveness declared as {declared} by a custom \
                 definition in .feluda.toml"
            ),
        );
        return declared;
    }

    // "GNU Lesser General Public License" names no version, so it has no id and stays as the
    // registry wrote it. Every version is copyleft all the same, so it is classified as its family.
    let stated = license_str;
    let license_str = spdx::unversioned_gnu_license(stated).unwrap_or(stated);

    // Registry keys are bare ids (`GPL-2.0`), so strip an SPDX `-only`/`-or-later`/`+`
    // modifier before the fallback lookup — suffixed ids must classify like their base
    // license (`GPL-2.0-or-later` is exactly as copyleft as `GPL-2.0`).
    let registry_entry = known_licenses
        .get(license_str)
        .or_else(|| known_licenses.get(spdx::base_id(license_str)));
    if let Some(license_data) = registry_entry {
        // Match against GitHub/choosealicense.com's own `conditions` vocabulary. These keys must
        // be spelled exactly as the API emits them — the correct key is `disclose-source`, NOT
        // `source-disclosure` (a non-existent key that silently matched nothing, so copyleft
        // licenses present in the registry were classified as non-restrictive; issue #31):
        //   - `disclose-source`        → strong copyleft source disclosure (GPL family)
        //   - `network-use-disclosure` → network/SaaS copyleft (AGPL)
        //   - `same-license`           → share-alike / weak copyleft (LGPL, MPL, EPL); strict only
        let restrictive_conditions: &[&str] = if strict {
            &["disclose-source", "network-use-disclosure", "same-license"]
        } else {
            &["disclose-source", "network-use-disclosure"]
        };
        return restrictive_conditions
            .iter()
            .any(|&c| license_data.conditions.iter().any(|cond| cond == c));
    }

    let is_restrictive = config
        .licenses
        .restrictive
        .iter()
        .any(|r| license_str.contains(r.as_str()) || stated.contains(r.as_str()));

    if !is_restrictive && strict && license_str.contains("Unknown") {
        return true;
    }

    is_restrictive
}

/// Check if a license is considered restrictive based on configuration and known licenses.
///
/// Handles compound SPDX expressions:
///   - `OR`  → not restrictive if ANY alternative is permissive.
///   - `AND` → restrictive if ANY component is restrictive.
pub fn is_license_restrictive(
    license: &Option<String>,
    known_licenses: &HashMap<String, License>,
    strict: bool,
) -> bool {
    log(
        LogLevel::Info,
        &format!("Checking if license is restrictive: {license:?} (strict={strict})"),
    );

    let config = match config::load_config() {
        Ok(cfg) => cfg,
        Err(e) => {
            log_error("Error loading configuration", &e);
            config::FeludaConfig::default()
        }
    };

    if license.as_deref() == Some("No License") {
        log(
            LogLevel::Warn,
            "No license specified, considering as restrictive",
        );
        return true;
    }

    if let Some(license_str) = license {
        log_debug(
            "Checking against known licenses",
            &known_licenses.keys().collect::<Vec<_>>(),
        );

        // `GPL-3 | file LICENSE` has no id, and the file can't be read from here, so the entry is
        // classified by the license it names. A definition for the whole text still wins.
        let named = spdx::named_beside_license_file(license_str)
            .filter(|_| custom_license_restrictiveness(license_str, &config).is_none());
        if let Some(named) = named {
            let restrictive = spdx::expression_is_restrictive(&spdx::parse(&named), &|id| {
                is_single_license_restrictive(id, known_licenses, &config, strict)
            });
            if restrictive {
                log(
                    LogLevel::Warn,
                    &format!("License {license_str} is restrictive, it names {named}"),
                );
                return true;
            }
        }

        // A parenthesis makes a title look compound: "GNU Library or Lesser General Public
        // License (LGPL)" is one license, and is classified whole.
        let one_title = spdx::unversioned_gnu_license(license_str).is_some();
        if spdx::is_compound(license_str) && !one_title {
            let expr = spdx::parse(license_str);
            let result = spdx::expression_is_restrictive(&expr, &|id| {
                is_single_license_restrictive(id, known_licenses, &config, strict)
            });
            log(
                LogLevel::Info,
                &format!("Compound expression '{license_str}' is_restrictive={result}"),
            );
            return result;
        }

        let result = is_single_license_restrictive(license_str, known_licenses, &config, strict);
        if result {
            log(
                LogLevel::Warn,
                &format!("License {license_str} is restrictive"),
            );
        } else {
            log(
                LogLevel::Info,
                &format!("License {license_str} is not restrictive"),
            );
        }
        return result;
    }

    if strict {
        log(
            LogLevel::Warn,
            "No license information available in strict mode, considering restrictive",
        );
        return true;
    }

    log(LogLevel::Warn, "No license information available");
    false
}

/// Classify findings for restrictiveness and OSI approval.
///
/// The scan sources that build their own findings rather than going through a language analyzer
/// (an ingested SBOM, a cataloged filesystem) all need this same last step, and they need it done
/// identically: the whole point of one pipeline is that a package classifies the same way whatever
/// discovered it. Compatibility against the project license is deliberately not done here, since
/// the shared pipeline annotates every source with it afterwards.
///
/// The known-license table is fetched once for the whole batch, not per finding.
pub fn classify_findings(findings: &mut [LicenseInfo], strict: bool) {
    let known_licenses = fetch_licenses_from_github().unwrap_or_else(|e| {
        log(
            LogLevel::Error,
            &format!("Failed to fetch known licenses from GitHub: {e}"),
        );
        HashMap::new()
    });

    for info in findings.iter_mut() {
        info.is_restrictive = is_license_restrictive(&info.license, &known_licenses, strict);
        info.osi_status = match &info.license {
            Some(license) => get_osi_status(license),
            None => OsiStatus::Unknown,
        };
    }
}

/// Whether a reported license value means "no license was resolved" rather than naming one.
///
/// Analyzers spell an unresolved license several ways depending on the ecosystem, and reports
/// must not fold any of them in with the permissive licenses: "we could not tell" is not "it is
/// fine" (issue #241).
pub fn is_unresolved_license(license: Option<&str>) -> bool {
    let Some(value) = license else {
        return true;
    };
    let value = value.trim();
    let lower = value.to_ascii_lowercase();
    value.is_empty()
        // Ruby, Java, .NET
        || lower == "unknown"
        // Node: "Unknown (failed to retrieve)"
        || lower.starts_with("unknown (")
        // Rust, and `LicenseInfo::get_license`'s rendering of `None`
        || lower == "no license"
}

/// Check if a license should be ignored from analysis
///
/// Returns true if the license is in the ignore list configured in `.feluda.toml`
/// or via `FELUDA_LICENSES_IGNORE` environment variable.
pub fn is_license_ignored(license: Option<&str>) -> bool {
    log(
        LogLevel::Info,
        &format!("Checking if license should be ignored: {license:?}"),
    );

    let config = match config::load_config() {
        Ok(cfg) => {
            log(LogLevel::Info, "Successfully loaded configuration");
            cfg
        }
        Err(e) => {
            log_error("Error loading configuration", &e);
            log(LogLevel::Warn, "Using default configuration");
            config::FeludaConfig::default()
        }
    };

    if let Some(license_str) = license {
        let is_ignored = config
            .licenses
            .ignore
            .iter()
            .any(|ignore_license| license_str.contains(ignore_license));

        if is_ignored {
            log(
                LogLevel::Info,
                &format!("License {license_str} matches ignore pattern in config"),
            );
        } else {
            log(
                LogLevel::Info,
                &format!("License {license_str} does not match any ignore pattern"),
            );
        }

        return is_ignored;
    }

    log(LogLevel::Info, "No license specified, not ignoring");
    false
}

/// This is the default configuration
const EMBEDDED_LICENSE_COMPATIBILITY_TOML: &str =
    include_str!("../config/license_compatibility.toml");

/// Load license compatibility matrix from external TOML file if available
/// Looks for the file in the following order:
/// 1. .feluda/license_compatibility.toml (user-specific config directory)
/// 2. Embedded configuration
fn load_compatibility_matrix() -> FeludaResult<HashMap<String, Vec<String>>> {
    log(
        LogLevel::Info,
        "Loading license compatibility matrix from TOML file",
    );

    // Only check for user-specific config in .feluda directory
    let config_paths = vec![Path::new(".feluda/license_compatibility.toml").to_path_buf()];

    let mut config_content = None;
    let mut used_path = None;

    for path in &config_paths {
        if path.exists() {
            log(
                LogLevel::Info,
                &format!("Found license compatibility config at: {}", path.display()),
            );
            match fs::read_to_string(path) {
                Ok(content) => {
                    config_content = Some(content);
                    used_path = Some(path);
                    break;
                }
                Err(e) => {
                    log(
                        LogLevel::Warn,
                        &format!("Failed to read {}: {}", path.display(), e),
                    );
                    continue;
                }
            }
        }
    }

    // Use embedded configuration as fallback if no external file is found
    let config_content = match config_content {
        Some(content) => content,
        None => {
            log(
                LogLevel::Info,
                "No external license compatibility config found, using embedded configuration",
            );
            EMBEDDED_LICENSE_COMPATIBILITY_TOML.to_string()
        }
    };

    let matrix: LicenseCompatibilityMatrix = toml::from_str(&config_content).map_err(|e| {
        let source = match &used_path {
            Some(path) => format!("external config file ({})", path.display()),
            None => "embedded configuration".to_string(),
        };
        log(
            LogLevel::Error,
            &format!("Failed to parse license compatibility {source}: {e}"),
        );
        std::io::Error::new(std::io::ErrorKind::InvalidData, e.to_string())
    })?;

    // Convert TOML structure to HashMap
    let entries = [
        ("MIT", &matrix.mit),
        ("Apache-2.0", &matrix.apache_2_0),
        ("GPL-3.0", &matrix.gpl_3_0),
        ("GPL-2.0", &matrix.gpl_2_0),
        ("AGPL-3.0", &matrix.agpl_3_0),
        ("LGPL-3.0", &matrix.lgpl_3_0),
        ("LGPL-2.1", &matrix.lgpl_2_1),
        ("LGPL-2.0", &matrix.lgpl_2_0),
        ("MPL-2.0", &matrix.mpl_2_0),
        ("BSD-3-Clause", &matrix.bsd_3_clause),
        ("BSD-2-Clause", &matrix.bsd_2_clause),
        ("ISC", &matrix.isc),
        ("0BSD", &matrix.bsd_0),
        ("Unlicense", &matrix.unlicense),
        ("WTFPL", &matrix.wtfpl),
    ];

    let result: HashMap<String, Vec<String>> = entries
        .iter()
        .filter_map(|(key, option_entry)| {
            option_entry
                .as_ref()
                .map(|entry| (key.to_string(), entry.compatible_with.clone()))
        })
        .collect();

    log(
        LogLevel::Info,
        &format!("Loaded {} license compatibility entries", result.len()),
    );
    Ok(result)
}

/// Get the compatibility matrix, loading it if not already cached
fn get_compatibility_matrix() -> &'static HashMap<String, Vec<String>> {
    #[cfg(not(test))]
    {
        COMPATIBILITY_MATRIX.get_or_init(|| {
            load_compatibility_matrix().unwrap_or_else(|e| {
                log(LogLevel::Error, &format!("Failed to load license compatibility matrix: {e}"));
                log(LogLevel::Error, "This is a critical error. The application cannot function without license compatibility data.");
                std::process::exit(1);
            })
        })
    }

    #[cfg(test)]
    {
        // For tests, use a thread-local storage to avoid the OnceLock static initialization issue
        use std::cell::RefCell;
        thread_local! {
            static MATRIX: RefCell<Option<HashMap<String, Vec<String>>>> = const { RefCell::new(None) };
        }

        // This is a hack to return a static reference from thread-local storage
        // We leak the memory in tests, which is acceptable for testing
        MATRIX.with(|m| {
            let mut matrix = m.borrow_mut();
            if matrix.is_none() {
                match load_compatibility_matrix() {
                    Ok(loaded_matrix) => {
                        *matrix = Some(loaded_matrix);
                    }
                    Err(e) => {
                        panic!(
                            "License compatibility configuration file not found during testing: {e}"
                        );
                    }
                }
            }

            // Leak the memory to get a static reference (only for tests)
            let leaked: &'static HashMap<String, Vec<String>> =
                Box::leak(Box::new(matrix.as_ref().unwrap().clone()));
            leaked
        })
    }
}

/// Check if a single (non-compound) dependency license ID is compatible with the project license.
fn is_single_license_compatible(
    dependency_license: &str,
    project_license: &str,
    strict: bool,
) -> LicenseCompatibility {
    let compatibility_matrix = get_compatibility_matrix();
    // The matrix is keyed by single ids and nothing splits a compound *project* license, so a project
    // that declares `A OR B` answers `Unknown` here (and `Incompatible` under `--strict`) rather than
    // checking the dependency against either half. Deliberate for now: choosing between the halves
    // for a whole project is a policy decision, and answering it wrongly would be worse than saying
    // it is unknown. A compound *dependency* license is handled above, in `is_license_compatible`.
    let norm_dep = table_key(dependency_license);
    let norm_proj = table_key(project_license);

    match compatibility_matrix.get(&norm_proj) {
        Some(compatible_licenses) => {
            if compatible_licenses.contains(&norm_dep) {
                LicenseCompatibility::Compatible
            } else {
                LicenseCompatibility::Incompatible
            }
        }
        None => {
            if strict {
                LicenseCompatibility::Incompatible
            } else {
                LicenseCompatibility::Unknown
            }
        }
    }
}

/// Check if a license is compatible with the base project license.
///
/// Handles compound SPDX expressions in `dependency_license`:
///   - `OR`  → compatible if ANY alternative is compatible with the project license.
///   - `AND` → compatible only if ALL components are compatible.
pub fn is_license_compatible(
    dependency_license: &str,
    project_license: &str,
    strict: bool,
) -> LicenseCompatibility {
    log(
        LogLevel::Info,
        &format!(
            "Checking compatibility: dependency={dependency_license} project={project_license} strict={strict}"
        ),
    );

    if spdx::is_compound(dependency_license) {
        let expr = spdx::parse(dependency_license);
        let result =
            spdx::expression_compatibility(&expr, project_license, strict, &|dep, proj, s| {
                is_single_license_compatible(dep, proj, s)
            });
        log(
            LogLevel::Info,
            &format!("Compound expression '{dependency_license}' compatibility={result}"),
        );
        return result;
    }

    let result = is_single_license_compatible(dependency_license, project_license, strict);
    log(
        LogLevel::Info,
        &format!("License {dependency_license} compatibility with {project_license}: {result}"),
    );
    result
}

/// The SPDX expression a license string names, or the string itself when nothing can name it.
///
/// A thin wrapper over [`spdx::stated_to_expression`], which is where registry wording ("Apache
/// License, Version 2.0", `GPL (>= 2)`) is read. Findings are rewritten once, in
/// [`normalize_findings`]; this is for the strings that never become a finding, such as a project
/// license typed as `--project-license "Apache 2.0"`.
pub(crate) fn normalize_license_id(license_id: &str) -> String {
    spdx::stated_to_expression(license_id).unwrap_or_else(|| license_id.to_string())
}

/// The key a single license has in the tables keyed by bare id: the OSI table and the
/// compatibility matrix. `GPL-2.0-or-later` and "GNU General Public License, version 2" are both
/// `GPL-2.0` there.
fn table_key(license_id: &str) -> String {
    spdx::base_id(&normalize_license_id(license_id)).to_string()
}

/// Rewrite each finding's license from the registry's wording to the SPDX expression it names.
///
/// Maven, CRAN, PyPI and NuGet state many licenses in words, and a title matches nothing
/// downstream: not the GitHub table, not the restrictive list, not the compatibility matrix, not
/// the SPDX list an SBOM writer checks. Rewriting it here, once, where a scan source's findings are
/// final, is what makes restrictiveness, OSI status, compatibility, the filters, every report
/// format and the SBOM writers agree about one license (#295).
///
/// The wording is kept in `stated_license`. A finding whose license already is the expression is
/// not touched, so running this twice changes nothing, and wording [`spdx::stated_to_expression`]
/// cannot name with confidence stays as written. A name that a custom definition in `.feluda.toml`
/// claims is the project's to classify and is left alone too.
pub fn normalize_findings(findings: &mut [LicenseInfo], strict: bool) {
    let config = config::load_config().unwrap_or_else(|e| {
        log_error("Error loading configuration", &e);
        config::FeludaConfig::default()
    });
    // Fetched on the first finding that needs reclassifying, which on many scans is none.
    let mut known_licenses: Option<HashMap<String, License>> = None;

    for info in findings.iter_mut() {
        let Some(stated) = info.license.clone() else {
            continue;
        };
        if is_unresolved_license(Some(&stated))
            || config.licenses.custom.iter().any(|rule| rule.id == stated)
        {
            continue;
        }
        let Some(expression) = spdx::stated_to_expression(&stated) else {
            continue;
        };
        if expression == stated {
            continue;
        }

        log(
            LogLevel::Info,
            &format!(
                "License of {} read as {expression} (stated: {stated})",
                info.name
            ),
        );
        let known_licenses = known_licenses.get_or_insert_with(|| {
            fetch_licenses_from_github().unwrap_or_else(|e| {
                log(
                    LogLevel::Error,
                    &format!("Failed to fetch known licenses from GitHub: {e}"),
                );
                HashMap::new()
            })
        });
        // An entry in the `restrictive` list may have been written against the wording.
        let listed_by_wording = config
            .licenses
            .restrictive
            .iter()
            .any(|entry| stated.contains(entry.as_str()));

        info.osi_status = get_osi_status(&expression);
        info.license = Some(expression);
        info.is_restrictive =
            listed_by_wording || is_license_restrictive(&info.license, known_licenses, strict);
        info.stated_license = Some(stated);
    }
}

/// A well-known license filename.
///
/// `implied_spdx` is `Some` when the filename alone is sufficient to identify the license
/// (e.g. `OFL.txt` → `OFL-1.1`).  Generic filenames like `LICENSE` leave it `None` and fall
/// through to content-based detection.
struct LicenseFilename {
    filename: &'static str,
    implied_spdx: Option<&'static str>,
}

/// Content-based detection rule.
///
/// The rule fires when **any** marker group matches, where a group matches when
/// **all** of its strings appear in the file content (OR-of-ANDs).  List more-specific
/// rules (more markers) before less-specific ones so the first match wins.
struct LicenseContentRule {
    spdx_id: &'static str,
    marker_groups: &'static [&'static [&'static str]],
}

/// Canonical set of license filenames to probe, in priority order.
///
/// To add support for a new license filename:
///   • Append a `LicenseFilename` entry here.
///   • If the filename unambiguously identifies the license, set `implied_spdx`.
///   • Otherwise leave `implied_spdx: None`; content rules below will handle detection.
static LICENSE_FILENAMES: &[LicenseFilename] = &[
    LicenseFilename {
        filename: "LICENSE",
        implied_spdx: None,
    },
    LicenseFilename {
        filename: "LICENSE.txt",
        implied_spdx: None,
    },
    LicenseFilename {
        filename: "LICENSE.md",
        implied_spdx: None,
    },
    LicenseFilename {
        filename: "license",
        implied_spdx: None,
    },
    LicenseFilename {
        filename: "COPYING",
        implied_spdx: None,
    },
    LicenseFilename {
        filename: "COPYING.md",
        implied_spdx: None,
    },
    // `copyright` is the Debian/vcpkg convention (e.g. /usr/share/doc/<pkg>/copyright).
    LicenseFilename {
        filename: "copyright",
        implied_spdx: None,
    },
    // OFL.txt is the conventional license file for font projects (e.g. Google Fonts).
    LicenseFilename {
        filename: "OFL.txt",
        implied_spdx: Some("OFL-1.1"),
    },
    LicenseFilename {
        filename: "OFL-1.1.txt",
        implied_spdx: Some("OFL-1.1"),
    },
];

/// Content-matching rules applied when a filename has no implied SPDX ID.
///
/// To add a new license:
///   • Add a `LicenseContentRule` with the SPDX identifier and one or more marker groups.
///   • Each group is a set of strings that must ALL appear in the file (logical AND).
///   • Multiple groups are tried in order; the first matching group wins (logical OR).
///   • Place more-specific rules (more markers) before less-specific ones.
static LICENSE_CONTENT_RULES: &[LicenseContentRule] = &[
    // GPL family must be ordered specific → general: AGPL and LGPL texts both
    // contain the "GNU GENERAL PUBLIC LICENSE" substring (via reference to GPL),
    // so they would otherwise match the GPL rules first.
    LicenseContentRule {
        spdx_id: "AGPL-3.0",
        marker_groups: &[&["GNU AFFERO GENERAL PUBLIC LICENSE", "Version 3"]],
    },
    LicenseContentRule {
        spdx_id: "LGPL-3.0",
        marker_groups: &[&["GNU LESSER GENERAL PUBLIC LICENSE", "Version 3"]],
    },
    LicenseContentRule {
        spdx_id: "LGPL-2.1",
        marker_groups: &[&["GNU LESSER GENERAL PUBLIC LICENSE", "Version 2.1"]],
    },
    LicenseContentRule {
        spdx_id: "GPL-3.0",
        marker_groups: &[&["GNU GENERAL PUBLIC LICENSE", "Version 3"]],
    },
    LicenseContentRule {
        spdx_id: "GPL-2.0",
        marker_groups: &[&["GNU GENERAL PUBLIC LICENSE", "Version 2"]],
    },
    LicenseContentRule {
        spdx_id: "Apache-2.0",
        marker_groups: &[&["Apache License", "Version 2.0"]],
    },
    LicenseContentRule {
        spdx_id: "MPL-2.0",
        marker_groups: &[&["Mozilla Public License", "Version 2.0"]],
    },
    // BSD-3 must come before BSD-2: "Neither the name" distinguishes them.
    LicenseContentRule {
        spdx_id: "BSD-3-Clause",
        marker_groups: &[&["BSD", "Redistribution and use", "Neither the name"]],
    },
    LicenseContentRule {
        spdx_id: "BSD-2-Clause",
        marker_groups: &[&["BSD", "Redistribution and use"]],
    },
    // OFL must come before MIT: the OFL grant text begins with "Permission is hereby
    // granted, free of charge" (the same opening as MIT), so OFL files would otherwise
    // match the MIT rule first.
    LicenseContentRule {
        spdx_id: "OFL-1.1",
        marker_groups: &[
            &["SIL OPEN FONT LICENSE"],
            &["This Font Software is licensed under the SIL Open Font License"],
        ],
    },
    LicenseContentRule {
        spdx_id: "MIT",
        marker_groups: &[
            &["MIT License"],
            // "associated documentation files" is MIT-specific phrasing — it
            // disambiguates from OFL/ISC/etc. which share the permission preamble.
            &[
                "Permission is hereby granted, free of charge",
                "associated documentation files",
            ],
        ],
    },
    LicenseContentRule {
        spdx_id: "ISC",
        marker_groups: &[&["ISC License"]],
    },
    // Unlicense text is distinctive and shares no preamble with the licenses above,
    // so ordering relative to them does not matter.
    LicenseContentRule {
        spdx_id: "Unlicense",
        marker_groups: &[
            &["This is free and unencumbered software released into the public domain"],
            &["unlicense.org"],
        ],
    },
];

/// Return the SPDX ID for the first content rule that matches `content`, or `None`.
fn match_license_content(content: &str) -> Option<&'static str> {
    for rule in LICENSE_CONTENT_RULES {
        for group in rule.marker_groups {
            if group.iter().all(|marker| content.contains(marker)) {
                return Some(rule.spdx_id);
            }
        }
    }
    None
}

/// The canonical BSD-3-Clause body, from the opening grant through the warranty disclaimer.
/// `{holder}` marks the copyright-holder name in clause 3, which is matched as a bounded
/// wildcard (see [`is_plausible_holder`]).
const CANONICAL_BSD_3_BODY: &str = "\
Redistribution and use in source and binary forms, with or without modification, are permitted provided that the following conditions are met:
1. Redistributions of source code must retain the above copyright notice, this list of conditions and the following disclaimer.
2. Redistributions in binary form must reproduce the above copyright notice, this list of conditions and the following disclaimer in the documentation and/or other materials provided with the distribution.
3. Neither the name of {holder} nor the names of its contributors may be used to endorse or promote products derived from this software without specific prior written permission.
THIS SOFTWARE IS PROVIDED BY THE COPYRIGHT HOLDERS AND CONTRIBUTORS \"AS IS\" AND ANY EXPRESS OR IMPLIED WARRANTIES, INCLUDING, BUT NOT LIMITED TO, THE IMPLIED WARRANTIES OF MERCHANTABILITY AND FITNESS FOR A PARTICULAR PURPOSE ARE DISCLAIMED. IN NO EVENT SHALL THE COPYRIGHT HOLDER OR CONTRIBUTORS BE LIABLE FOR ANY DIRECT, INDIRECT, INCIDENTAL, SPECIAL, EXEMPLARY, OR CONSEQUENTIAL DAMAGES (INCLUDING, BUT NOT LIMITED TO, PROCUREMENT OF SUBSTITUTE GOODS OR SERVICES; LOSS OF USE, DATA, OR PROFITS; OR BUSINESS INTERRUPTION) HOWEVER CAUSED AND ON ANY THEORY OF LIABILITY, WHETHER IN CONTRACT, STRICT LIABILITY, OR TORT (INCLUDING NEGLIGENCE OR OTHERWISE) ARISING IN ANY WAY OUT OF THE USE OF THIS SOFTWARE, EVEN IF ADVISED OF THE POSSIBILITY OF SUCH DAMAGE.";

/// The canonical BSD-2-Clause body: the same as BSD-3 without clause 3 ("Neither the name
/// of ... nor the names of its contributors"), so it carries no wildcard.
const CANONICAL_BSD_2_BODY: &str = "\
Redistribution and use in source and binary forms, with or without modification, are permitted provided that the following conditions are met:
1. Redistributions of source code must retain the above copyright notice, this list of conditions and the following disclaimer.
2. Redistributions in binary form must reproduce the above copyright notice, this list of conditions and the following disclaimer in the documentation and/or other materials provided with the distribution.
THIS SOFTWARE IS PROVIDED BY THE COPYRIGHT HOLDERS AND CONTRIBUTORS \"AS IS\" AND ANY EXPRESS OR IMPLIED WARRANTIES, INCLUDING, BUT NOT LIMITED TO, THE IMPLIED WARRANTIES OF MERCHANTABILITY AND FITNESS FOR A PARTICULAR PURPOSE ARE DISCLAIMED. IN NO EVENT SHALL THE COPYRIGHT HOLDER OR CONTRIBUTORS BE LIABLE FOR ANY DIRECT, INDIRECT, INCIDENTAL, SPECIAL, EXEMPLARY, OR CONSEQUENTIAL DAMAGES (INCLUDING, BUT NOT LIMITED TO, PROCUREMENT OF SUBSTITUTE GOODS OR SERVICES; LOSS OF USE, DATA, OR PROFITS; OR BUSINESS INTERRUPTION) HOWEVER CAUSED AND ON ANY THEORY OF LIABILITY, WHETHER IN CONTRACT, STRICT LIABILITY, OR TORT (INCLUDING NEGLIGENCE OR OTHERWISE) ARISING IN ANY WAY OUT OF THE USE OF THIS SOFTWARE, EVEN IF ADVISED OF THE POSSIBILITY OF SUCH DAMAGE.";

/// The BSD-3 / BSD-2 bodies normalised once (whitespace, case and list markers folded), so a
/// scan does not re-normalise the templates on every license file it compares.
static CANONICAL_BSD_3_NORMALIZED: LazyLock<String> =
    LazyLock::new(|| normalize_license_body(CANONICAL_BSD_3_BODY));
static CANONICAL_BSD_2_NORMALIZED: LazyLock<String> =
    LazyLock::new(|| normalize_license_body(CANONICAL_BSD_2_BODY));

/// The bzip2-1.0.6 grant, from the opening line through the warranty disclaimer.
const BZIP2_BODY: &str = "\
Redistribution and use in source and binary forms, with or without modification, are permitted provided that the following conditions are met:
1. Redistributions of source code must retain the above copyright notice, this list of conditions and the following disclaimer.
2. The origin of this software must not be misrepresented; you must not claim that you wrote the original software. If you use this software in a product, an acknowledgment in the product documentation would be appreciated but is not required.
3. Altered source versions must be plainly marked as such, and must not be misrepresented as being the original software.
4. The name of the author may not be used to endorse or promote products derived from this software without specific prior written permission.
THIS SOFTWARE IS PROVIDED BY THE AUTHOR ``AS IS'' AND ANY EXPRESS OR IMPLIED WARRANTIES, INCLUDING, BUT NOT LIMITED TO, THE IMPLIED WARRANTIES OF MERCHANTABILITY AND FITNESS FOR A PARTICULAR PURPOSE ARE DISCLAIMED. IN NO EVENT SHALL THE AUTHOR BE LIABLE FOR ANY DIRECT, INDIRECT, INCIDENTAL, SPECIAL, EXEMPLARY, OR CONSEQUENTIAL DAMAGES (INCLUDING, BUT NOT LIMITED TO, PROCUREMENT OF SUBSTITUTE GOODS OR SERVICES; LOSS OF USE, DATA, OR PROFITS; OR BUSINESS INTERRUPTION) HOWEVER CAUSED AND ON ANY THEORY OF LIABILITY, WHETHER IN CONTRACT, STRICT LIABILITY, OR TORT (INCLUDING NEGLIGENCE OR OTHERWISE) ARISING IN ANY WAY OUT OF THE USE OF THIS SOFTWARE, EVEN IF ADVISED OF THE POSSIBILITY OF SUCH DAMAGE.";

/// The whole CFITSIO license file.
const CFITSIO_TEXT: &str = "\
Copyright (Unpublished--all rights reserved under the copyright laws of the United States), U.S. Government as represented by the Administrator of the National Aeronautics and Space Administration. No copyright is claimed in the United States under Title 17, U.S. Code.
Permission to freely use, copy, modify, and distribute this software and its documentation without fee is hereby granted, provided that this copyright notice and disclaimer of warranty appears in all copies.
DISCLAIMER:
THE SOFTWARE IS PROVIDED 'AS IS' WITHOUT ANY WARRANTY OF ANY KIND, EITHER EXPRESSED, IMPLIED, OR STATUTORY, INCLUDING, BUT NOT LIMITED TO, ANY WARRANTY THAT THE SOFTWARE WILL CONFORM TO SPECIFICATIONS, ANY IMPLIED WARRANTIES OF MERCHANTABILITY, FITNESS FOR A PARTICULAR PURPOSE, AND FREEDOM FROM INFRINGEMENT, AND ANY WARRANTY THAT THE DOCUMENTATION WILL CONFORM TO THE SOFTWARE, OR ANY WARRANTY THAT THE SOFTWARE WILL BE ERROR FREE. IN NO EVENT SHALL NASA BE LIABLE FOR ANY DAMAGES, INCLUDING, BUT NOT LIMITED TO, DIRECT, INDIRECT, SPECIAL OR CONSEQUENTIAL DAMAGES, ARISING OUT OF, RESULTING FROM, OR IN ANY WAY CONNECTED WITH THIS SOFTWARE, WHETHER OR NOT BASED UPON WARRANTY, CONTRACT, TORT , OR OTHERWISE, WHETHER OR NOT INJURY WAS SUSTAINED BY PERSONS OR PROPERTY OR OTHERWISE, AND WHETHER OR NOT LOSS WAS SUSTAINED FROM, OR AROSE OUT OF THE RESULTS OF, OR USE OF, THE SOFTWARE OR SERVICES PROVIDED HEREUNDER.";

static BZIP2_NORMALIZED: LazyLock<String> = LazyLock::new(|| normalize_license_body(BZIP2_BODY));
static CFITSIO_NORMALIZED: LazyLock<String> =
    LazyLock::new(|| normalize_license_body(CFITSIO_TEXT));

/// Strip a single leading list marker (`1.`, `2)`, `*`, `-`, `•`) from an already-trimmed
/// line. The marker must be followed by whitespace (or end the line) so a token like `2.0`
/// is left untouched.
fn strip_leading_list_marker(line: &str) -> &str {
    for bullet in ["* ", "- ", "• "] {
        if let Some(rest) = line.strip_prefix(bullet) {
            return rest.trim_start();
        }
    }
    let digits = line.bytes().take_while(u8::is_ascii_digit).count();
    if digits > 0 && digits < line.len() {
        let after = &line[digits..];
        if let Some(rest) = after.strip_prefix('.').or_else(|| after.strip_prefix(')')) {
            if rest.is_empty() || rest.starts_with(char::is_whitespace) {
                return rest.trim_start();
            }
        }
    }
    line
}

/// Normalise a license body for template comparison: drop a leading list marker on each
/// line, collapse every run of whitespace to a single space, and lowercase. This makes the
/// comparison insensitive to line wrapping, indentation and clause numbering, following the
/// structural matching described in issue #273.
fn normalize_license_body(s: &str) -> String {
    let mut tokens: Vec<&str> = Vec::new();
    for line in s.lines() {
        for token in strip_leading_list_marker(line.trim()).split_whitespace() {
            tokens.push(token);
        }
    }
    tokens.join(" ").to_lowercase()
}

/// True when `holder` plausibly names a copyright holder rather than license text the clause-3
/// wildcard has swallowed. Clause 3 reads "Neither the name of &lt;holder&gt; nor the names of
/// its contributors", and a real holder is a short name ("the copyright holder", an
/// organisation). A run that is over-long, carries a mid-holder sentence break
/// ("... holder. 4. This software ...") or an enumerated-clause marker is additional license
/// text injected between the anchors, not a name. A trailing `.` on the final token is kept,
/// so an abbreviation such as "Example, Inc." is accepted.
fn is_plausible_holder(holder: &str) -> bool {
    const MAX_HOLDER_LEN: usize = 80;
    if holder.is_empty() || holder.len() > MAX_HOLDER_LEN {
        return false;
    }
    // A name has no clause punctuation; "Jane Doe; you may not ..." is a restriction.
    if holder.contains([';', ':']) {
        return false;
    }
    let tokens: Vec<&str> = holder.split_whitespace().collect();
    for (i, token) in tokens.iter().enumerate() {
        // A bare enumerator ("4.", "5)") is a list marker, never part of a name.
        let stripped = token.trim_end_matches(['.', ')']);
        if !stripped.is_empty() && stripped.bytes().all(|b| b.is_ascii_digit()) {
            return false;
        }
        // A sentence break before the final token splits the name from injected clauses.
        if i + 1 < tokens.len() && token.ends_with('.') {
            return false;
        }
    }
    true
}

/// True when a normalised body equals the BSD-3 template, treating the copyright holder in
/// clause 3 ("Neither the name of {holder}") as a bounded wildcard: the span standing in for
/// `{holder}` must still look like a name (see [`is_plausible_holder`]).
fn matches_bsd3_template(normalized_body: &str) -> bool {
    let Some((prefix, suffix)) = CANONICAL_BSD_3_NORMALIZED.split_once("{holder}") else {
        return false;
    };
    let Some(after_prefix) = normalized_body.strip_prefix(prefix) else {
        return false;
    };
    let Some(holder) = after_prefix.strip_suffix(suffix) else {
        return false;
    };
    is_plausible_holder(holder)
}

/// Detect a canonical BSD-2-Clause or BSD-3-Clause text that the marker rules miss (issue #273).
///
/// A canonical BSD file need not contain the word "BSD" anywhere, so the marker rules in
/// [`LICENSE_CONTENT_RULES`] (which require it) skip it, and substring markers cannot separate
/// it from its many `Redistribution and use` relatives — ZPL-2.1, Sleepycat, BSD-4-Clause, the
/// use-restricted variants (No-Military, No-Nuclear, OpenWebUI, Attribution, LBNL) and
/// BSD-2-Clause-Patent — without mis-resolving some of them to a permissive id. This runs as a
/// fallback **after** the marker rules, so a titled file (`BSD 3-Clause License ...`) still
/// resolves through them.
///
/// Following the SPDX matching guidelines, the text is compared against the canonical template
/// structurally:
///
/// 1. Before `Redistribution and use`: only a copyright line (`Copyright`, `(c)`, `©`) or
///    "All rights reserved", or blank lines. A concatenated file (a GPL package quoting one
///    bundled BSD block, or a Debian `copyright` aggregating several grants) carries other
///    prose here and is rejected, so it is never resolved to a single permissive id.
/// 2. From `Redistribution and use` to `SUCH DAMAGE.`: equal to the canonical body once
///    whitespace, case and list markers are normalised, with the clause-3 holder as a bounded
///    wildcard. An added clause or paragraph fails this (BSD-3-Clause-OpenWebUI/-Attribution/
///    -LBNL, BSD-2-Clause-Patent).
/// 3. After `SUCH DAMAGE.`: whitespace only (BSD-3-Clause-No-Military-License,
///    BSD-3-Clause-No-Nuclear-License-2014 append their restriction here).
///
/// When nothing matches the result is `None` — resolvable later through ClearlyDefined —
/// rather than a wrong permissive id.
fn match_canonical_bsd(content: &str) -> Option<&'static str> {
    let lower = content.to_lowercase();
    let start = lower.find("redistribution and use")?;
    let end = start + lower[start..].find("such damage.")? + "such damage.".len();

    // 1. Only a copyright line or "all rights reserved" precedes the grant. Matching on the
    //    line *start* (not a bare `contains`) rejects prose like "parts copyright Bar are
    //    under the terms below".
    let preamble_ok = lower[..start].lines().all(|line| {
        let line = line.trim();
        line.is_empty()
            || line.starts_with("copyright")
            || line.starts_with("(c)")
            || line.starts_with('\u{00a9}')
            || line.starts_with("all rights reserved")
    });
    if !preamble_ok {
        return None;
    }

    // 3. Nothing but whitespace follows the disclaimer.
    if !lower[end..].trim().is_empty() {
        return None;
    }

    // 2. The body matches a canonical template.
    //    "COPYRIGHT OWNER" is as common as "COPYRIGHT HOLDER" in the disclaimer.
    let body = normalize_license_body(&lower[start..end]).replace(
        "in no event shall the copyright owner or contributors",
        "in no event shall the copyright holder or contributors",
    );
    if matches_bsd3_template(&body) {
        return Some("BSD-3-Clause");
    }
    if body == *CANONICAL_BSD_2_NORMALIZED {
        return Some("BSD-2-Clause");
    }
    None
}

/// Detect the bzip2 and CFITSIO licenses, which name no license and resemble BSD and MIT.
///
/// The whole file has to be the license: a notice file that quotes one of them among others
/// would otherwise resolve to a single permissive id.
fn match_canonical_text(content: &str) -> Option<&'static str> {
    let text = normalize_license_body(content);
    if text == *CFITSIO_NORMALIZED {
        return Some("CFITSIO");
    }

    let (preamble, trailer) = text.split_once(BZIP2_NORMALIZED.as_str())?;
    let preamble = preamble.trim_start_matches(['-', ' ']).trim_end();
    let trailer = trailer.trim_matches(['-', ' ']);
    let preamble_ok = preamble.starts_with("this program, \"bzip2\", the associated library")
        && preamble.ends_with("all rights reserved.")
        && preamble.len() <= 200;
    let trailer_ok =
        trailer.is_empty() || (trailer.starts_with("julian seward,") && trailer.len() <= 100);
    (preamble_ok && trailer_ok).then_some("bzip2-1.0.6")
}

/// The user-defined license definitions from `.feluda.toml`.
///
/// Read per call, like [`is_license_restrictive`] and [`is_license_ignored`] alongside it. Callers
/// reach this only after a license file has actually been read, so the call count tracks the
/// number of license texts in a scan rather than the number of directories walked. Loading per
/// call also keeps `feluda watch` honest: it re-scans in-process, so a cached snapshot would go on
/// applying definitions the user has since edited away.
fn custom_license_rules() -> Vec<config::CustomLicense> {
    match config::load_config() {
        Ok(cfg) => cfg.licenses.custom,
        Err(e) => {
            log_error("Error loading custom license definitions", &e);
            Vec::new()
        }
    }
}

/// Return the id of the first user-defined license definition whose markers all appear in
/// `content`, or `None` when no custom rule matches.
fn match_custom_license_content(content: &str) -> Option<String> {
    let rules = custom_license_rules();
    let matched = rules.iter().find(|rule| {
        // A markerless rule would match everything; `validate_custom` rejects those, but a
        // config that failed to load must not turn into a catch-all either.
        !rule.match_all.is_empty()
            && rule
                .match_all
                .iter()
                .all(|marker| content.contains(marker.as_str()))
    })?;

    log(
        LogLevel::Info,
        &format!(
            "License text matched custom definition '{}' from .feluda.toml",
            matched.id
        ),
    );
    Some(matched.id.clone())
}

/// The declared restrictiveness of a custom license definition for `license_str`, if any rule
/// names that id and sets `restrictive`.
fn custom_license_restrictiveness(
    license_str: &str,
    config: &config::FeludaConfig,
) -> Option<bool> {
    config
        .licenses
        .custom
        .iter()
        .find(|rule| rule.id == license_str)
        .and_then(|rule| rule.restrictive)
}

/// Detect a license's SPDX identifier from the **text content** of a license file
/// (`LICENSE`, `COPYING`, …) or any blob of license text.
///
/// Returns a canonical SPDX id (e.g. `"MIT"`, `"Apache-2.0"`) when the content matches a
/// known license, or `None` otherwise. This is the single shared implementation that every
/// language analyzer's local-license-file fallback routes through, so detection stays
/// consistent (and SPDX-correct) across ecosystems.
///
/// User-defined definitions from `.feluda.toml` are tried before the built-in rules, so a project
/// can both name a license Feluda does not know and correct one it places wrongly (issue #21).
pub fn detect_license_from_content(content: &str) -> Option<String> {
    if let Some(custom_id) = match_custom_license_content(content) {
        return Some(custom_id);
    }
    if let Some(id) = match_license_content(content) {
        return Some(id.to_string());
    }
    // Fallback: a canonical BSD-2/BSD-3 text that never names "BSD" is missed by the marker
    // rules above; match it structurally against the canonical template (issue #273).
    match_canonical_bsd(content)
        .or_else(|| match_canonical_text(content))
        .map(str::to_string)
}

/// The standardised SPDX source-header marker (SPDX spec, Annex E).
const SPDX_HEADER_MARKER: &str = "SPDX-License-Identifier:";

/// Maximum number of leading lines scanned for an `SPDX-License-Identifier:` tag.
/// Headers sit at the top of a file (optionally after a shebang or copyright banner), so
/// bounding the scan keeps large source files from being read in full and stops a tag buried
/// deep in the body from producing a false match.
const SOURCE_HEADER_SCAN_LINES: usize = 30;

/// Maximum directory depth descended when scanning a package's source for SPDX headers.
const SOURCE_HEADER_MAX_DEPTH: usize = 3;

/// Maximum number of source files inspected per directory before giving up. Caps the cost of
/// the fallback on large packages; when present, the header is conventionally on every file.
const SOURCE_HEADER_MAX_FILES: usize = 50;

/// File extensions whose leading comments are scanned for an SPDX header.
pub(crate) const SOURCE_HEADER_EXTENSIONS: &[&str] = &[
    "rs", "js", "jsx", "ts", "tsx", "mjs", "cjs", "py", "go", "rb", "java", "kt", "kts", "c", "h",
    "cc", "cpp", "cxx", "hpp", "hh", "cs", "php", "swift", "scala", "r",
];

/// Strip a trailing block-comment terminator (`*/`, `-->`) from a header line so the extracted
/// tag value isn't polluted by the comment syntax that closes it.
fn strip_comment_terminator(s: &str) -> &str {
    let s = s.trim_end();
    for terminator in ["*/", "-->"] {
        if let Some(stripped) = s.strip_suffix(terminator) {
            return stripped.trim_end();
        }
    }
    s
}

/// Extract an SPDX license expression from the leading comment region of a source file's
/// `content`.
///
/// Scans only the first [`SOURCE_HEADER_SCAN_LINES`] lines for the `SPDX-License-Identifier:`
/// marker (matched as a substring, so every comment style — `//`, `#`, `/* */`, `--`,
/// `<!-- -->` — works), strips a trailing block-comment terminator, and validates the value
/// through [`spdx::parse_strict`]. Returns the canonical expression string — so compounds like
/// `(MIT OR Apache-2.0)` flow through intact rather than as a literal — or `None` when no valid
/// tag is found, including when the marker appears only as prose (strict parsing rejects
/// anything that isn't a well-formed expression).
pub fn detect_license_from_source_header(content: &str) -> Option<String> {
    for line in content.lines().take(SOURCE_HEADER_SCAN_LINES) {
        let Some((_, after)) = line.split_once(SPDX_HEADER_MARKER) else {
            continue;
        };
        let expr = strip_comment_terminator(after).trim();
        if spdx::parse_strict(expr).is_some() {
            return Some(expr.to_string());
        }
    }
    None
}

/// Read at most [`SOURCE_HEADER_SCAN_LINES`] lines from `path` without loading the whole file,
/// so the header scan stays cheap on large sources. Returns `None` on any read error (e.g. a
/// non-UTF-8 file), which simply skips that file.
pub(crate) fn read_header_region(path: &Path) -> Option<String> {
    let file = match File::open(path) {
        Ok(file) => file,
        Err(err) => {
            log_debug(
                &format!(
                    "Failed to open source file for header scan: {}",
                    path.display()
                ),
                &err,
            );
            return None;
        }
    };

    let mut reader = BufReader::new(file);
    let mut header = String::new();
    let mut line = String::new();
    for _ in 0..SOURCE_HEADER_SCAN_LINES {
        line.clear();
        match reader.read_line(&mut line) {
            Ok(0) => break,
            Ok(_) => header.push_str(&line),
            Err(err) => {
                log_debug(
                    &format!(
                        "Failed to read source file for header scan: {}",
                        path.display()
                    ),
                    &err,
                );
                return None;
            }
        }
    }
    Some(header)
}

/// Scan a directory's source files for an `SPDX-License-Identifier:` header, returning the
/// first valid expression found, or `None`.
///
/// This is the source-header companion to the license-file probe in [`detect_license_in_dir`],
/// applied only as a last resort. The walk is bounded — it honours `.gitignore`, descends at
/// most [`SOURCE_HEADER_MAX_DEPTH`] levels, inspects at most [`SOURCE_HEADER_MAX_FILES`] files,
/// considers only recognised source extensions, and reads only each file's leading region — so
/// it stays cheap and is unlikely to pick up a vendored file's foreign header. Entries are
/// visited in a stable order so the result is deterministic.
fn detect_spdx_header_in_dir(dir: &Path) -> Option<String> {
    let walker = WalkBuilder::new(dir)
        .max_depth(Some(SOURCE_HEADER_MAX_DEPTH))
        .sort_by_file_path(|a, b| a.cmp(b))
        .build();

    let mut files_scanned = 0;
    for entry in walker.flatten() {
        if files_scanned >= SOURCE_HEADER_MAX_FILES {
            break;
        }
        if !entry.file_type().is_some_and(|ft| ft.is_file()) {
            continue;
        }

        let path = entry.path();
        let is_source = path
            .extension()
            .and_then(|ext| ext.to_str())
            .is_some_and(|ext| {
                SOURCE_HEADER_EXTENSIONS
                    .iter()
                    .any(|known| known.eq_ignore_ascii_case(ext))
            });
        if !is_source {
            continue;
        }

        files_scanned += 1;
        let Some(header) = read_header_region(path) else {
            continue;
        };
        if let Some(spdx) = detect_license_from_source_header(&header) {
            log(
                LogLevel::Info,
                &format!(
                    "Detected {spdx} license from SPDX header in {}",
                    path.display()
                ),
            );
            return Some(spdx);
        }
    }
    None
}

/// Probe a directory for a conventional license file (`LICENSE`, `COPYING`, …) and return
/// its canonical SPDX id, or `None` if no recognizable license is found.
///
/// This is the directory-level companion to [`detect_license_from_content`]: every language
/// analyzer's local-license-file fallback routes through it, so the filename list and the
/// filename → SPDX shortcuts (e.g. `OFL.txt` → `OFL-1.1`) stay defined in exactly one place.
///
/// Detection runs in two stages, strictly in priority order: first the conventional license
/// files, then — only if none resolves — a bounded scan of the directory's source files for an
/// `SPDX-License-Identifier:` header (see [`detect_spdx_header_in_dir`]). The header scan is a
/// last resort, so a real license file always wins.
///
/// File contents go through [`detect_license_from_content`] rather than the built-in rules
/// directly, so user-defined definitions from `.feluda.toml` apply here too. The one thing they
/// cannot override is a filename with an implied id, which resolves before any content is read.
pub fn detect_license_in_dir(dir: &Path) -> Option<String> {
    for entry in LICENSE_FILENAMES {
        let license_path = dir.join(entry.filename);
        if !license_path.exists() {
            continue;
        }

        // Filename alone is sufficient (e.g. OFL.txt → OFL-1.1).
        if let Some(spdx) = entry.implied_spdx {
            return Some(spdx.to_string());
        }

        match fs::read_to_string(&license_path) {
            Ok(content) => {
                if let Some(spdx) = detect_license_from_content(&content) {
                    return Some(spdx);
                }
            }
            Err(err) => {
                log_debug(
                    &format!("Failed to read license file: {}", license_path.display()),
                    &err,
                );
            }
        }
    }

    // Fallback: no conventional license file resolved — scan source headers.
    detect_spdx_header_in_dir(dir)
}

/// Read the raw text of the first license file found in `dir`, or `None` if the directory has no
/// readable license file.
///
/// This is the text-returning companion to [`detect_license_in_dir`]: that function resolves a
/// canonical SPDX id, whereas this one returns the verbatim license text for inclusion in a
/// generated `THIRD_PARTY_LICENSES` document. It first tries the canonical [`LICENSE_FILENAMES`]
/// in priority order, then falls back to scanning for variant filenames — dual-licensed crates
/// routinely ship `LICENSE-MIT`/`LICENSE-APACHE`, and others use `LICENCE`, `LICENSE.rst`,
/// `COPYING.LESSER`, etc. Empty/whitespace-only files are skipped so a stray placeholder doesn't
/// shadow a real license.
pub fn read_license_text_in_dir(dir: &Path) -> Option<String> {
    for entry in LICENSE_FILENAMES {
        let license_path = dir.join(entry.filename);
        match fs::read_to_string(&license_path) {
            Ok(content) if !content.trim().is_empty() => return Some(content),
            _ => continue,
        }
    }

    // Fallback: scan the directory for variant license filenames the canonical list misses.
    let mut candidates: Vec<PathBuf> = fs::read_dir(dir)
        .ok()?
        .flatten()
        .map(|entry| entry.path())
        .filter(|path| path.is_file() && looks_like_license_file(path))
        .collect();
    // Deterministic order so a fixed choice is made among e.g. LICENSE-APACHE / LICENSE-MIT.
    candidates.sort();

    for path in candidates {
        match fs::read_to_string(&path) {
            Ok(content) if !content.trim().is_empty() => return Some(content),
            _ => continue,
        }
    }

    None
}

/// Whether a path's filename looks like a license file (`LICENSE*`, `LICENCE*`, `COPYING*`),
/// excluding source files so we never mistake code (e.g. `license.go`) for license text.
fn looks_like_license_file(path: &Path) -> bool {
    const CODE_EXTENSIONS: &[&str] = &[
        "rs", "go", "py", "js", "ts", "c", "h", "cpp", "cc", "hpp", "java", "rb", "cs", "php",
        "sh", "toml", "json", "yaml", "yml", "lock",
    ];

    if let Some(ext) = path.extension().and_then(|e| e.to_str()) {
        if CODE_EXTENSIONS.contains(&ext.to_ascii_lowercase().as_str()) {
            return false;
        }
    }

    path.file_name()
        .and_then(|name| name.to_str())
        .map(|name| {
            let upper = name.to_ascii_uppercase();
            upper.starts_with("LICENSE")
                || upper.starts_with("LICENCE")
                || upper.starts_with("COPYING")
        })
        .unwrap_or(false)
}

/// Detect the project's license
pub fn detect_project_license(project_path: &str) -> FeludaResult<Option<String>> {
    log(
        LogLevel::Info,
        &format!("Detecting license for project at path: {project_path}"),
    );

    if let Some(spdx) = detect_license_in_dir(Path::new(project_path)) {
        log(
            LogLevel::Info,
            &format!("Detected {spdx} license from project license file"),
        );
        return Ok(Some(spdx));
    }

    // Check package.json for Node.js projects
    let package_json_path = Path::new(project_path).join("package.json");
    if package_json_path.exists() {
        log(
            LogLevel::Info,
            &format!("Found package.json at {}", package_json_path.display()),
        );

        match fs::read_to_string(&package_json_path) {
            Ok(content) => match serde_json::from_str::<Value>(&content) {
                Ok(json) => {
                    if let Some(license) = json.get("license").and_then(|l| l.as_str()) {
                        log(
                            LogLevel::Info,
                            &format!("Detected license from package.json: {license}"),
                        );
                        return Ok(Some(license.to_string()));
                    }
                }
                Err(err) => {
                    log(
                        LogLevel::Error,
                        &format!("Failed to parse package.json: {err}"),
                    );
                }
            },
            Err(err) => {
                log(
                    LogLevel::Error,
                    &format!(
                        "Failed to read package.json: {}",
                        package_json_path.display()
                    ),
                );
                log_debug("Error details", &err);
            }
        }
    }

    // Check Cargo.toml for Rust projects
    let cargo_toml_path = Path::new(project_path).join("Cargo.toml");
    if cargo_toml_path.exists() {
        log(
            LogLevel::Info,
            &format!("Found Cargo.toml at {}", cargo_toml_path.display()),
        );

        match fs::read_to_string(&cargo_toml_path) {
            Ok(content) => match toml::from_str::<TomlValue>(&content) {
                Ok(toml) => {
                    if let Some(package) = toml.as_table().and_then(|t| t.get("package")) {
                        if let Some(license) = package.get("license").and_then(|l| l.as_str()) {
                            log(
                                LogLevel::Info,
                                &format!("Detected license from Cargo.toml: {license}"),
                            );
                            return Ok(Some(license.to_string()));
                        }
                    }
                }
                Err(err) => {
                    log(
                        LogLevel::Error,
                        &format!("Failed to parse Cargo.toml: {err}"),
                    );
                }
            },
            Err(err) => {
                log(
                    LogLevel::Error,
                    &format!("Failed to read Cargo.toml: {}", cargo_toml_path.display()),
                );
                log_debug("Error details", &err);
            }
        }
    }

    // Check pyproject.toml for Python projects
    let pyproject_toml_path = Path::new(project_path).join("pyproject.toml");
    if pyproject_toml_path.exists() {
        log(
            LogLevel::Info,
            &format!("Found pyproject.toml at {}", pyproject_toml_path.display()),
        );

        match fs::read_to_string(&pyproject_toml_path) {
            Ok(content) => match toml::from_str::<TomlValue>(&content) {
                Ok(toml) => {
                    if let Some(project) = toml.as_table().and_then(|t| t.get("project")) {
                        if let Some(license_info) = project.get("license") {
                            if let Some(license) = license_info.as_str() {
                                log(
                                    LogLevel::Info,
                                    &format!("Detected license from pyproject.toml: {license}"),
                                );
                                return Ok(Some(license.to_string()));
                            } else if let Some(license_table) = license_info.as_table() {
                                if let Some(license_text) =
                                    license_table.get("text").and_then(|t| t.as_str())
                                {
                                    log(
                                        LogLevel::Info,
                                        &format!(
                                            "Detected license from pyproject.toml: {license_text}"
                                        ),
                                    );
                                    return Ok(Some(license_text.to_string()));
                                }
                            }
                        }
                    }
                }
                Err(err) => {
                    log(
                        LogLevel::Error,
                        &format!("Failed to parse pyproject.toml: {err}"),
                    );
                }
            },
            Err(err) => {
                log(
                    LogLevel::Error,
                    &format!(
                        "Failed to read pyproject.toml: {}",
                        pyproject_toml_path.display()
                    ),
                );
                log_debug("Error details", &err);
            }
        }
    }

    log(LogLevel::Warn, "No license detected for project");
    Ok(None)
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    #[test]
    fn test_license_compatibility_display() {
        assert_eq!(LicenseCompatibility::Compatible.to_string(), "Compatible");
        assert_eq!(
            LicenseCompatibility::Incompatible.to_string(),
            "Incompatible"
        );
        assert_eq!(LicenseCompatibility::Unknown.to_string(), "Unknown");
    }

    #[test]
    fn test_license_info_methods() {
        let info = LicenseInfo {
            name: "test_package".to_string(),
            version: "1.0.0".to_string(),
            license: Some("MIT".to_string()),
            is_restrictive: false,
            compatibility: LicenseCompatibility::Compatible,
            osi_status: OsiStatus::Approved,
            ecosystem: Ecosystem::Cargo,
            sub_project: None,
            qualifiers: Default::default(),
            stated_license: None,
        };

        assert_eq!(info.name(), "test_package");
        assert_eq!(info.version(), "1.0.0");
        assert_eq!(info.get_license(), "MIT");
        assert!(!info.is_restrictive());
        assert_eq!(info.compatibility(), &LicenseCompatibility::Compatible);
    }

    #[test]
    fn test_license_info_no_license() {
        let info = LicenseInfo {
            name: "test_package".to_string(),
            version: "1.0.0".to_string(),
            license: None,
            is_restrictive: true,
            compatibility: LicenseCompatibility::Unknown,
            osi_status: OsiStatus::Unknown,
            ecosystem: Ecosystem::Cargo,
            sub_project: None,
            qualifiers: Default::default(),
            stated_license: None,
        };

        assert_eq!(info.get_license(), "No License");
    }

    #[test]
    fn test_license_info_derives_its_purl_from_the_ecosystem() {
        let npm = LicenseInfo {
            name: "@babel/core".to_string(),
            version: "7.24.0".to_string(),
            license: Some("MIT".to_string()),
            is_restrictive: false,
            compatibility: LicenseCompatibility::Compatible,
            osi_status: OsiStatus::Approved,
            ecosystem: Ecosystem::Npm,
            sub_project: None,
            qualifiers: Default::default(),
            stated_license: None,
        };

        assert_eq!(npm.purl().as_deref(), Some("pkg:npm/%40babel/core@7.24.0"));

        // Same name, different ecosystem, different package.
        let cargo = LicenseInfo {
            name: "core".to_string(),
            ecosystem: Ecosystem::Cargo,
            ..npm.clone()
        };
        assert_ne!(npm.purl(), cargo.purl());
    }

    #[test]
    fn test_license_info_serializes_ecosystem_and_purl() {
        let info = LicenseInfo {
            name: "serde".to_string(),
            version: "1.0.219".to_string(),
            license: Some("MIT".to_string()),
            is_restrictive: false,
            compatibility: LicenseCompatibility::Compatible,
            osi_status: OsiStatus::Approved,
            ecosystem: Ecosystem::Cargo,
            sub_project: None,
            qualifiers: Default::default(),
            stated_license: None,
        };

        let json: serde_json::Value = serde_json::to_value(&info).unwrap();
        assert_eq!(json["name"], "serde");
        assert_eq!(json["version"], "1.0.219");
        assert_eq!(json["license"], "MIT");
        assert_eq!(json["is_restrictive"], false);
        assert_eq!(json["ecosystem"], "cargo");
        assert_eq!(json["purl"], "pkg:cargo/serde@1.0.219");
        // Unset optional fields stay out of the report, as before.
        assert!(json.get("sub_project").is_none());
    }

    fn finding(name: &str, license: &str) -> LicenseInfo {
        LicenseInfo {
            name: name.to_string(),
            version: "1.0.0".to_string(),
            license: Some(license.to_string()),
            is_restrictive: false,
            compatibility: LicenseCompatibility::Unknown,
            osi_status: OsiStatus::Unknown,
            ecosystem: Ecosystem::Maven,
            sub_project: None,
            qualifiers: Default::default(),
            stated_license: None,
        }
    }

    #[test]
    fn test_stated_license_is_serialized_only_when_the_license_was_rewritten() {
        let mut info = finding("guava", "Apache-2.0");
        let json = serde_json::to_value(&info).unwrap();
        assert!(json.get("stated_license").is_none(), "{json:#}");

        info.stated_license = Some("Apache License, Version 2.0".to_string());
        let json = serde_json::to_value(&info).unwrap();
        assert_eq!(json["license"], "Apache-2.0");
        assert_eq!(json["stated_license"], "Apache License, Version 2.0");
    }

    #[test]
    #[serial_test::serial]
    fn test_normalize_findings_rewrites_wording_and_reclassifies() {
        let mut findings = vec![
            finding("worded", "GPL (>= 2)"),
            finding("titled", "Apache License, Version 2.0"),
            finding("template", "MIT + file LICENSE"),
            finding("already-an-id", "MIT"),
            finding("unnameable", "Acme Shared Source License"),
            finding("unresolved", "Unknown"),
        ];
        normalize_findings(&mut findings, false);

        fn by_name<'a>(findings: &'a [LicenseInfo], name: &str) -> &'a LicenseInfo {
            findings.iter().find(|info| info.name == name).unwrap()
        }

        // The analyzer classified the wording, which matches nothing. The id is copyleft.
        let worded = by_name(&findings, "worded");
        assert_eq!(worded.license.as_deref(), Some("GPL-2.0-or-later"));
        assert_eq!(worded.stated_license.as_deref(), Some("GPL (>= 2)"));
        assert!(worded.is_restrictive);
        assert_eq!(worded.osi_status, OsiStatus::Approved);

        let titled = by_name(&findings, "titled");
        assert_eq!(titled.license.as_deref(), Some("Apache-2.0"));
        assert_eq!(
            titled.stated_license.as_deref(),
            Some("Apache License, Version 2.0")
        );
        assert!(!titled.is_restrictive);
        assert_eq!(titled.osi_status, OsiStatus::Approved);

        assert_eq!(
            by_name(&findings, "template").license.as_deref(),
            Some("MIT")
        );

        // Nothing to rewrite, so nothing is recorded as rewritten.
        for name in ["already-an-id", "unnameable", "unresolved"] {
            assert_eq!(by_name(&findings, name).stated_license, None, "{name}");
        }
        assert_eq!(
            by_name(&findings, "unnameable").license.as_deref(),
            Some("Acme Shared Source License")
        );
        assert_eq!(
            by_name(&findings, "unresolved").license.as_deref(),
            Some("Unknown")
        );

        // A second pass finds ids, and leaves both the id and the wording alone.
        normalize_findings(&mut findings, false);
        let worded = by_name(&findings, "worded");
        assert_eq!(worded.license.as_deref(), Some("GPL-2.0-or-later"));
        assert_eq!(worded.stated_license.as_deref(), Some("GPL (>= 2)"));
    }

    #[test]
    #[serial_test::serial]
    fn test_unversioned_gnu_titles_are_restrictive_without_an_id() {
        // An empty table is what an offline run has: the restrictive list answers.
        let offline = HashMap::new();
        for title in [
            "GNU General Public License",
            "GNU Lesser General Public License",
            "GNU Affero General Public License",
            "GNU Library or Lesser General Public License (LGPL)",
        ] {
            assert!(
                is_license_restrictive(&Some(title.to_string()), &offline, false),
                "{title}"
            );
        }
        // A choice with a permissive license in it is not copyleft.
        assert!(!is_license_restrictive(
            &Some("GPL or MIT".to_string()),
            &offline,
            false
        ));
    }

    #[test]
    #[serial_test::serial]
    fn test_gnu_licenses_with_a_license_file_are_restrictive() {
        let registry = registry_with(&[
            ("GPL-2.0", &["disclose-source"]),
            ("GPL-3.0", &["disclose-source"]),
            ("AGPL-3.0", &["disclose-source", "network-use-disclosure"]),
            ("LGPL-3.0", &["disclose-source"]),
            ("MIT", &["include-copyright"]),
        ]);
        let restrictive =
            |text: &str| is_license_restrictive(&Some(text.to_string()), &registry, false);
        for license in ["GPL-2", "GPL-3", "AGPL-3", "LGPL-3", "GPL (>= 2)"] {
            for file in ["| file LICENSE", "+ file LICENSE", "+ file LICENCE"] {
                let text = format!("{license} {file}");
                assert!(restrictive(&text), "{text}");
            }
        }
        for text in [
            "MIT + file LICENSE",
            "GPL-2 | MIT + file LICENSE",
            "GPL-3 | MIT | file LICENSE",
            "file LICENSE",
        ] {
            assert!(!restrictive(text), "{text}");
        }

        // The reported text stays as written.
        let mut findings = vec![finding("ergm", "GPL-3 + file LICENSE")];
        normalize_findings(&mut findings, false);
        assert_eq!(findings[0].license.as_deref(), Some("GPL-3 + file LICENSE"));
    }

    #[test]
    fn test_the_tables_answer_modified_ids_and_wording_by_the_bare_id() {
        assert_eq!(table_key("GPL-2.0-or-later"), "GPL-2.0");
        assert_eq!(table_key("GPL-3.0-only"), "GPL-3.0");
        assert_eq!(table_key("GPL (>= 2)"), "GPL-2.0");
        assert_eq!(table_key("Apache License (>= 2.0)"), "Apache-2.0");

        assert_eq!(get_osi_status("GPL-2.0-or-later"), OsiStatus::Approved);
        assert_eq!(get_osi_status("GPL-3.0-only"), OsiStatus::Approved);

        assert_eq!(
            is_single_license_compatible("LGPL-2.1-or-later", "GPL-3.0", false),
            LicenseCompatibility::Compatible
        );
        assert_eq!(
            is_single_license_compatible("MIT + file LICENSE", "MIT", false),
            LicenseCompatibility::Compatible
        );
        assert_eq!(
            is_single_license_compatible("GPL-3.0-or-later", "MIT", false),
            LicenseCompatibility::Incompatible
        );
    }

    #[test]
    fn test_normalize_license_id() {
        assert_eq!(normalize_license_id("MIT"), "MIT");
        assert_eq!(normalize_license_id("mit"), "MIT");
        assert_eq!(normalize_license_id("Apache 2.0"), "Apache-2.0");
        assert_eq!(normalize_license_id("APACHE-2.0"), "Apache-2.0");
        assert_eq!(normalize_license_id("GPL 3.0"), "GPL-3.0");
        assert_eq!(normalize_license_id("gpl-3.0"), "GPL-3.0");
        assert_eq!(normalize_license_id("LGPL 3.0"), "LGPL-3.0");
        assert_eq!(normalize_license_id("MPL 2.0"), "MPL-2.0");
        assert_eq!(normalize_license_id("BSD 3-Clause"), "BSD-3-Clause");
        assert_eq!(normalize_license_id("BSD 2-Clause"), "BSD-2-Clause");
        assert_eq!(normalize_license_id("Unknown License"), "Unknown License");
        assert_eq!(normalize_license_id("  MIT  "), "MIT");
    }

    /// The `<name>` a Maven POM carries, which is prose rather than an id.
    #[test]
    fn test_normalize_pom_license_names() {
        assert_eq!(
            normalize_license_id("Apache License, Version 2.0"),
            "Apache-2.0"
        );
        assert_eq!(
            normalize_license_id("The Apache Software License, Version 2.0"),
            "Apache-2.0"
        );
        assert_eq!(normalize_license_id("EPL 2.0"), "EPL-2.0");
        assert_eq!(
            normalize_license_id("Eclipse Public License - v 2.0"),
            "EPL-2.0"
        );
        assert_eq!(normalize_license_id("EPL 1.0"), "EPL-1.0");
        assert_eq!(normalize_license_id("CDDL 1.1"), "CDDL-1.1");
        assert_eq!(normalize_license_id("CDDL 1.0"), "CDDL-1.0");
        assert_eq!(
            normalize_license_id("GPL2 w/ CPE"),
            "GPL-2.0 WITH Classpath-exception-2.0"
        );
        assert_eq!(
            normalize_license_id("CDDL + GPLv2 with classpath exception"),
            "CDDL-1.1 OR GPL-2.0 WITH Classpath-exception-2.0"
        );
        assert_eq!(
            normalize_license_id("CDDL/GPLv2+CE"),
            "CDDL-1.1 OR GPL-2.0 WITH Classpath-exception-2.0"
        );
        // An explicit version still wins over the versionless default.
        assert_eq!(
            normalize_license_id("CDDL 1.0 + GPLv2 with classpath exception"),
            "CDDL-1.0 OR GPL-2.0 WITH Classpath-exception-2.0"
        );
        assert_eq!(
            normalize_license_id("Dual license consisting of the CDDL v1.1 and GPL v2"),
            "CDDL-1.1 OR GPL-2.0 WITH Classpath-exception-2.0"
        );
        // The old name of LGPL-2.0, which must not be answered as GPL or as LGPL-2.1.
        assert_eq!(
            normalize_license_id("GNU Library General Public License, version 2"),
            "LGPL-2.0"
        );
        assert_eq!(
            normalize_license_id("GNU Library General Public License, version 2.1"),
            "LGPL-2.1"
        );
        // A classpath exception does not move an LGPL name into the GPL family.
        assert_eq!(
            normalize_license_id("LGPL 2.1 with classpath exception"),
            "LGPL-2.1"
        );
        // The id itself, without the old name: LGPL-2.1 has its own arm and 2.0 is not 2.1.
        assert_eq!(normalize_license_id("LGPL-2.0"), "LGPL-2.0");
        assert_eq!(normalize_license_id("LGPL-2.1"), "LGPL-2.1");
        // No version in the name, no id: 2.1 and 3.0 are both "the LGPL", so the prose stays.
        assert_eq!(
            normalize_license_id("GNU Lesser General Public License"),
            "GNU Lesser General Public License"
        );
        assert_eq!(
            normalize_license_id("GNU Lesser General Public License, version 2.1"),
            "LGPL-2.1"
        );
        assert_eq!(
            normalize_license_id("GNU General Public License, version 2"),
            "GPL-2.0"
        );
        assert_eq!(
            normalize_license_id("GNU Affero General Public License v3"),
            "AGPL-3.0"
        );
        assert_eq!(
            normalize_license_id("Mozilla Public License 2.0"),
            "MPL-2.0"
        );
    }

    #[test]
    #[ignore] // Skip this test due to static initialization issues in test runner
    fn test_is_license_compatible_mit_project() {
        assert_eq!(
            is_license_compatible("MIT", "MIT", false),
            LicenseCompatibility::Compatible
        );
        assert_eq!(
            is_license_compatible("BSD-2-Clause", "MIT", false),
            LicenseCompatibility::Compatible
        );
        assert_eq!(
            is_license_compatible("BSD-3-Clause", "MIT", false),
            LicenseCompatibility::Compatible
        );
        assert_eq!(
            is_license_compatible("Apache-2.0", "MIT", false),
            LicenseCompatibility::Compatible
        );
        assert_eq!(
            is_license_compatible("LGPL-3.0", "MIT", false),
            LicenseCompatibility::Incompatible
        );
        assert_eq!(
            is_license_compatible("MPL-2.0", "MIT", false),
            LicenseCompatibility::Incompatible
        );
        assert_eq!(
            is_license_compatible("GPL-3.0", "MIT", false),
            LicenseCompatibility::Incompatible
        );
    }

    #[test]
    fn test_detect_project_license_mit_file() {
        let temp_dir = TempDir::new().unwrap();
        let license_path = temp_dir.path().join("LICENSE");

        std::fs::write(
            &license_path,
            "MIT License\n\nPermission is hereby granted, free of charge...",
        )
        .unwrap();

        let result = detect_project_license(temp_dir.path().to_str().unwrap()).unwrap();
        assert_eq!(result, Some("MIT".to_string()));
    }

    #[test]
    fn test_detect_project_license_ofl_filename() {
        // OFL.txt is the canonical font license file; filename alone should suffice.
        let temp_dir = TempDir::new().unwrap();
        std::fs::write(temp_dir.path().join("OFL.txt"), "some font license text").unwrap();
        let result = detect_project_license(temp_dir.path().to_str().unwrap()).unwrap();
        assert_eq!(result, Some("OFL-1.1".to_string()));
    }

    #[test]
    fn test_detect_project_license_ofl_content_in_license_file() {
        // When only a generic LICENSE file is present, content-based detection must fire.
        let temp_dir = TempDir::new().unwrap();
        std::fs::write(
            temp_dir.path().join("LICENSE"),
            "SIL OPEN FONT LICENSE\nVersion 1.1",
        )
        .unwrap();
        let result = detect_project_license(temp_dir.path().to_str().unwrap()).unwrap();
        assert_eq!(result, Some("OFL-1.1".to_string()));
    }

    #[test]
    fn test_detect_project_license_lgpl_not_misidentified_as_gpl() {
        // Regression: LGPL text contains "GNU GENERAL PUBLIC LICENSE" via reference,
        // so without correct rule ordering it would be misidentified as GPL-3.0.
        let temp_dir = TempDir::new().unwrap();
        std::fs::write(
            temp_dir.path().join("LICENSE"),
            "GNU LESSER GENERAL PUBLIC LICENSE\nVersion 3\n\
             This version of the GNU Lesser General Public License incorporates \
             the terms and conditions of version 3 of the GNU General Public License.",
        )
        .unwrap();
        let result = detect_project_license(temp_dir.path().to_str().unwrap()).unwrap();
        assert_eq!(result, Some("LGPL-3.0".to_string()));
    }

    #[test]
    fn test_detect_project_license_ofl_in_license_not_misidentified_as_mit() {
        // Regression: OFL grant text starts with the same "Permission is hereby granted,
        // free of charge" preamble as MIT, so without correct rule ordering it would be
        // misidentified as MIT.
        let temp_dir = TempDir::new().unwrap();
        std::fs::write(
            temp_dir.path().join("LICENSE"),
            "SIL OPEN FONT LICENSE Version 1.1\n\n\
             Permission is hereby granted, free of charge, to any person obtaining \
             a copy of the Font Software, to use, study, copy, merge, embed, modify...",
        )
        .unwrap();
        let result = detect_project_license(temp_dir.path().to_str().unwrap()).unwrap();
        assert_eq!(result, Some("OFL-1.1".to_string()));
    }

    #[test]
    fn test_detect_project_license_no_license() {
        let temp_dir = TempDir::new().unwrap();

        let result = detect_project_license(temp_dir.path().to_str().unwrap()).unwrap();
        assert_eq!(result, None);
    }

    #[test]
    fn test_is_unresolved_license() {
        // The three spellings analyzers use for "nothing resolved", plus casing and padding.
        assert!(is_unresolved_license(None));
        assert!(is_unresolved_license(Some("Unknown")));
        assert!(is_unresolved_license(Some("unknown")));
        assert!(is_unresolved_license(Some("No License")));
        assert!(is_unresolved_license(Some("  no license  ")));
        assert!(is_unresolved_license(Some("")));
        assert!(is_unresolved_license(Some("Unknown (failed to retrieve)")));

        assert!(!is_unresolved_license(Some("MIT")));
        assert!(!is_unresolved_license(Some("GPL-3.0-or-later")));
        // A real SPDX id that merely contains the word must not be swept up.
        assert!(!is_unresolved_license(Some("LicenseRef-unknown-vendor")));
    }

    #[test]
    fn test_is_license_ignored_with_no_license() {
        // Should return false when no license is provided
        assert!(!is_license_ignored(None));
    }

    #[test]
    fn test_is_license_ignored_not_in_ignore_list() {
        // License not in ignore list should return false
        // This test assumes no ignore list is configured
        let result = is_license_ignored(Some("GPL-3.0"));
        // Since we can't easily mock the config in this context,
        // we just verify it doesn't panic
        let _ = result;
    }

    #[test]
    fn test_is_license_ignored_empty_license() {
        // Empty string should return false
        assert!(!is_license_ignored(Some("")));
    }

    #[test]
    fn test_detect_license_from_content_returns_spdx_ids() {
        // The shared detector returns canonical SPDX ids, not free-form labels.
        assert_eq!(
            detect_license_from_content("MIT License\n\nCopyright (c) 2024"),
            Some("MIT".to_string())
        );
        assert_eq!(
            detect_license_from_content("Apache License\nVersion 2.0"),
            Some("Apache-2.0".to_string())
        );
        assert_eq!(
            detect_license_from_content("GNU GENERAL PUBLIC LICENSE\nVersion 2, June 1991"),
            Some("GPL-2.0".to_string())
        );
    }

    #[test]
    fn test_detect_license_from_content_lgpl_not_gpl() {
        // Regression guard: the old per-language detectors matched the bare "GPL"
        // substring before "LGPL", so an LGPL file was reported as GPL.
        let lgpl = "GNU LESSER GENERAL PUBLIC LICENSE\nVersion 3, 29 June 2007";
        assert_eq!(
            detect_license_from_content(lgpl),
            Some("LGPL-3.0".to_string())
        );
    }

    #[test]
    fn test_detect_license_from_content_unlicense() {
        let unlicense = "This is free and unencumbered software released into the public domain.";
        assert_eq!(
            detect_license_from_content(unlicense),
            Some("Unlicense".to_string())
        );
    }

    #[test]
    fn test_detect_license_from_content_no_match() {
        assert_eq!(detect_license_from_content("Some random content"), None);
    }

    // Issue #273: canonical BSD-2/BSD-3 texts that never contain the word "BSD" are matched
    // structurally against the canonical template, as a fallback after the marker rules.

    fn bsd3_body(holder: &str) -> String {
        CANONICAL_BSD_3_BODY.replace("{holder}", holder)
    }

    #[test]
    fn test_canonical_bsd3_without_the_word_bsd() {
        // Real crates like `subtle` and `encoding_rs` ship the canonical BSD-3 text with no
        // "BSD" marker, so the marker rules skip them; the template resolves them.
        let text = format!(
            "Copyright (c) 2024 The Example Project. All rights reserved.\n\n{}",
            bsd3_body("the copyright holder")
        );
        assert!(!text.contains("BSD"));
        assert_eq!(
            detect_license_from_content(&text),
            Some("BSD-3-Clause".to_string())
        );
    }

    #[test]
    fn test_canonical_bsd2_without_the_word_bsd() {
        let text = format!(
            "Copyright (c) 2024 Example Authors. All rights reserved.\n\n{}",
            CANONICAL_BSD_2_BODY
        );
        assert!(!text.contains("BSD"));
        assert_eq!(
            detect_license_from_content(&text),
            Some("BSD-2-Clause".to_string())
        );
    }

    #[test]
    fn test_canonical_bsd3_two_line_copyright_preamble() {
        // The common GitHub form puts "All rights reserved." on its own line.
        let text = format!(
            "Copyright (c) 2024 The Example Developers\nAll rights reserved.\n\n{}",
            bsd3_body("the copyright holder")
        );
        assert_eq!(
            detect_license_from_content(&text),
            Some("BSD-3-Clause".to_string())
        );
    }

    #[test]
    fn test_titled_bsd3_still_resolved_by_marker_rules() {
        // The GitHub template with a `BSD 3-Clause License` title line keeps resolving
        // through the kept marker rules; the template alone would reject the title line.
        let text = format!(
            "BSD 3-Clause License\n\nCopyright (c) 2024 Example. All rights reserved.\n\n{}",
            bsd3_body("Example")
        );
        assert_eq!(
            detect_license_from_content(&text),
            Some("BSD-3-Clause".to_string())
        );
        assert_eq!(match_canonical_bsd(&text), None);
    }

    #[test]
    fn test_holder_with_trailing_abbreviation_is_accepted() {
        // A real holder ending in an abbreviation ("Example, Inc.") is still a name.
        let text = format!(
            "Copyright (c) 2024 Example, Inc. All rights reserved.\n\n{}",
            bsd3_body("Example, Inc.")
        );
        assert_eq!(
            detect_license_from_content(&text),
            Some("BSD-3-Clause".to_string())
        );
    }

    #[test]
    fn test_holder_wildcard_rejects_injected_clauses() {
        // The clause-3 holder is a bounded wildcard: a restriction injected between the
        // anchors must not resolve to BSD-3 (#277).
        let injected = "the copyright holder. 4. This software may not be used in any \
             military or nuclear facility. 5. Neither the name of Jane Doe";
        let text = format!(
            "Copyright (c) 2024 Example. All rights reserved.\n\n{}",
            bsd3_body(injected)
        );
        assert_eq!(detect_license_from_content(&text), None);

        // A short restriction with no sentence break still is not a name.
        let text = format!(
            "Copyright (c) 2024 Example. All rights reserved.\n\n{}",
            bsd3_body("Jane Doe; you may not use this software for military purposes")
        );
        assert_eq!(detect_license_from_content(&text), None);
    }

    #[test]
    fn test_preamble_rejects_loose_copyright_prose() {
        // Only a copyright line or "All rights reserved" may precede the grant; prose that
        // merely contains "copyright" must not pass (#277).
        let text = format!(
            "parts copyright Bar are under the terms below\n\n{}",
            CANONICAL_BSD_2_BODY
        );
        assert_eq!(detect_license_from_content(&text), None);
    }

    #[test]
    fn test_gpl_quoting_a_bsd_block_stays_unknown() {
        // A GPL file that bundles a BSD notice (no "BSD" word, GPL prose in the preamble)
        // must not collapse to a single permissive id.
        let text = format!(
            "This program is free software; you can redistribute it under the terms of the \
             GNU General Public License.\n\nThe bundled component is licensed as follows:\n\n\
             Copyright (c) 2024 Bundled. All rights reserved.\n\n{}",
            bsd3_body("the copyright holder")
        );
        assert_eq!(detect_license_from_content(&text), None);
    }

    #[test]
    fn test_post_disclaimer_restriction_is_not_plain_bsd() {
        // A No-Military/No-Nuclear style restriction appended after the disclaimer keeps the
        // text out of plain BSD-3.
        let text = format!(
            "Copyright (c) 2024 Example. All rights reserved.\n\n{}\n\nThis software may not \
             be used by any military organisation.",
            bsd3_body("the copyright holder")
        );
        assert_eq!(detect_license_from_content(&text), None);
    }

    #[test]
    fn test_extra_clause_is_not_plain_bsd() {
        // An added enumerated clause (BSD-4-Clause / Attribution style) fails the body match.
        let four_clause = format!(
            "Copyright (c) 2024 Example. All rights reserved.\n\n{}",
            bsd3_body("the copyright holder").replace(
                "3. Neither the name",
                "3. All advertising materials mentioning features or use of this software \
                 must display the following acknowledgement.\n4. Neither the name"
            )
        );
        assert_eq!(detect_license_from_content(&four_clause), None);
    }

    /// A license file as its project ships it.
    fn license_fixture(name: &str) -> String {
        let path = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tests/fixtures/licenses")
            .join(name);
        fs::read_to_string(path).expect("license fixture should be readable")
    }

    #[test]
    fn test_bsd_disclaimer_naming_the_copyright_owner() {
        let openblas = license_fixture("openblas.txt");
        assert!(openblas.contains("THE COPYRIGHT OWNER OR CONTRIBUTORS"));
        assert_eq!(
            detect_license_from_content(&openblas).as_deref(),
            Some("BSD-3-Clause")
        );

        let bsd2 = format!(
            "Copyright (c) 2024 Example\n\n{}",
            CANONICAL_BSD_2_BODY.replace("COPYRIGHT HOLDER OR", "COPYRIGHT OWNER OR")
        );
        assert_eq!(
            detect_license_from_content(&bsd2).as_deref(),
            Some("BSD-2-Clause")
        );
    }

    #[test]
    fn test_bzip2_and_cfitsio_texts() {
        assert_eq!(
            detect_license_from_content(&license_fixture("bzip2.txt")).as_deref(),
            Some("bzip2-1.0.6")
        );
        assert_eq!(
            detect_license_from_content(&license_fixture("cfitsio.txt")).as_deref(),
            Some("CFITSIO")
        );
    }

    #[test]
    fn test_bzip2_and_cfitsio_quoted_among_other_terms_stay_unknown() {
        for name in ["bzip2.txt", "cfitsio.txt"] {
            let file = license_fixture(name);
            let before = format!("This product may not be resold. It bundles:\n\n{file}");
            assert_eq!(detect_license_from_content(&before), None);
            let after = format!("{file}\nThis software may not be used commercially.\n");
            assert_eq!(detect_license_from_content(&after), None);
        }
    }

    #[test]
    fn test_detect_license_in_dir_content() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(
            dir.path().join("LICENSE"),
            "Apache License\nVersion 2.0, January 2004",
        )
        .unwrap();
        assert_eq!(
            detect_license_in_dir(dir.path()),
            Some("Apache-2.0".to_string())
        );
    }

    #[test]
    fn test_detect_license_in_dir_implied_from_filename() {
        // OFL.txt resolves from the filename alone, even with empty content.
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("OFL.txt"), "").unwrap();
        assert_eq!(
            detect_license_in_dir(dir.path()),
            Some("OFL-1.1".to_string())
        );
    }

    #[test]
    fn test_detect_license_in_dir_copying() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(
            dir.path().join("COPYING"),
            "GNU GENERAL PUBLIC LICENSE\nVersion 3, 29 June 2007",
        )
        .unwrap();
        assert_eq!(
            detect_license_in_dir(dir.path()),
            Some("GPL-3.0".to_string())
        );
    }

    #[test]
    fn test_detect_license_in_dir_none() {
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(detect_license_in_dir(dir.path()), None);
    }

    #[test]
    fn test_read_license_text_in_dir_returns_raw_text() {
        let dir = tempfile::tempdir().unwrap();
        let body = "MIT License\n\nCopyright (c) 2026 Someone\n\nPermission is hereby granted";
        fs::write(dir.path().join("LICENSE"), body).unwrap();
        assert_eq!(read_license_text_in_dir(dir.path()).as_deref(), Some(body));
    }

    #[test]
    fn test_read_license_text_in_dir_none_when_absent() {
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(read_license_text_in_dir(dir.path()), None);
    }

    #[test]
    fn test_read_license_text_in_dir_skips_empty_file() {
        let dir = tempfile::tempdir().unwrap();
        // An empty LICENSE must not shadow a real COPYING further down the priority list.
        fs::write(dir.path().join("LICENSE"), "   \n\t\n").unwrap();
        fs::write(dir.path().join("COPYING"), "GNU GENERAL PUBLIC LICENSE").unwrap();
        assert_eq!(
            read_license_text_in_dir(dir.path()).as_deref(),
            Some("GNU GENERAL PUBLIC LICENSE")
        );
    }

    #[test]
    fn test_read_license_text_in_dir_variant_filenames() {
        // Dual-licensed crates (e.g. serde) ship LICENSE-APACHE / LICENSE-MIT, which the
        // canonical filename list doesn't contain; the fallback scan must find them.
        let dir = tempfile::tempdir().unwrap();
        fs::write(
            dir.path().join("LICENSE-APACHE"),
            "Apache License\nVersion 2.0",
        )
        .unwrap();
        fs::write(dir.path().join("LICENSE-MIT"), "MIT License").unwrap();
        // Sorted order picks LICENSE-APACHE deterministically.
        assert_eq!(
            read_license_text_in_dir(dir.path()).as_deref(),
            Some("Apache License\nVersion 2.0")
        );
    }

    #[test]
    fn test_read_license_text_in_dir_ignores_source_files() {
        // A source file named license.go must never be returned as license text.
        let dir = tempfile::tempdir().unwrap();
        fs::write(
            dir.path().join("license.go"),
            "package main\n// not a license",
        )
        .unwrap();
        assert_eq!(read_license_text_in_dir(dir.path()), None);
    }

    fn license_with_conditions(spdx: &str, conditions: &[&str]) -> License {
        License {
            title: spdx.to_string(),
            spdx_id: spdx.to_string(),
            permissions: Vec::new(),
            conditions: conditions.iter().map(|c| c.to_string()).collect(),
            limitations: Vec::new(),
        }
    }

    fn registry_with(entries: &[(&str, &[&str])]) -> HashMap<String, License> {
        entries
            .iter()
            .map(|(spdx, conds)| (spdx.to_string(), license_with_conditions(spdx, conds)))
            .collect()
    }

    #[test]
    fn test_registry_gpl_is_restrictive_in_default_mode() {
        // Regression for #31: a GPL-family license present in the registry was classified as
        // non-restrictive in the default (non-strict) mode because the code matched a
        // non-existent condition key (`source-disclosure`). GitHub reports GPL-3.0 with the
        // real key `disclose-source`.
        let registry = registry_with(&[(
            "GPL-3.0",
            &[
                "include-copyright",
                "document-changes",
                "disclose-source",
                "same-license",
            ],
        )]);
        assert!(is_license_restrictive(
            &Some("GPL-3.0".to_string()),
            &registry,
            false
        ));
        assert!(is_license_restrictive(
            &Some("GPL-3.0".to_string()),
            &registry,
            true
        ));
    }

    #[test]
    fn test_registry_agpl_is_restrictive_via_network_disclosure() {
        let registry = registry_with(&[(
            "AGPL-3.0",
            &[
                "include-copyright",
                "disclose-source",
                "network-use-disclosure",
                "same-license",
            ],
        )]);
        assert!(is_license_restrictive(
            &Some("AGPL-3.0".to_string()),
            &registry,
            false
        ));
    }

    #[test]
    fn test_registry_matches_only_or_later_suffixed_ids() {
        // Registry keys are bare ids (`GPL-2.0`); SPDX `-only`/`-or-later`/`+` modifiers must
        // classify like their base license instead of falling through to the config list
        // (which does not cover every GPL-family version).
        let registry = registry_with(&[("GPL-2.0", &["include-copyright", "disclose-source"])]);
        for id in ["GPL-2.0-or-later", "GPL-2.0-only", "GPL-2.0+"] {
            assert!(
                is_license_restrictive(&Some(id.to_string()), &registry, false),
                "{id} should classify like GPL-2.0"
            );
        }
    }

    #[test]
    fn test_registry_permissive_not_restrictive() {
        let registry = registry_with(&[
            ("MIT", &["include-copyright"]),
            ("Apache-2.0", &["include-copyright", "document-changes"]),
        ]);
        assert!(!is_license_restrictive(
            &Some("MIT".to_string()),
            &registry,
            false
        ));
        assert!(!is_license_restrictive(
            &Some("Apache-2.0".to_string()),
            &registry,
            false
        ));
    }

    #[test]
    fn test_custom_definition_overrides_registry_restrictiveness() {
        // Issue #21: an explicit declaration beats both the registry and the restrictive list, in
        // both directions. Exercised through `is_single_license_restrictive` because that is where
        // the config is in hand; the end-to-end wiring is covered in tests/parser_integration.rs.
        let registry = registry_with(&[
            ("GPL-3.0", &["disclose-source"]),
            ("MIT", &["include-copyright"]),
        ]);
        let declare = |id: &str, restrictive: Option<bool>| config::FeludaConfig {
            licenses: config::LicenseConfig {
                custom: vec![config::CustomLicense {
                    id: id.to_string(),
                    match_all: vec!["marker".to_string()],
                    restrictive,
                }],
                ..Default::default()
            },
            ..Default::default()
        };

        // Registry says restrictive, the declaration says otherwise.
        assert!(!is_single_license_restrictive(
            "GPL-3.0",
            &registry,
            &declare("GPL-3.0", Some(false)),
            false
        ));
        // And the reverse: a permissive id a project wants flagged.
        assert!(is_single_license_restrictive(
            "MIT",
            &registry,
            &declare("MIT", Some(true)),
            false
        ));
        // A bespoke id feluda knows nothing about resolves purely from the declaration.
        assert!(is_single_license_restrictive(
            "LicenseRef-acme-internal",
            &registry,
            &declare("LicenseRef-acme-internal", Some(true)),
            false
        ));
        // Omitting `restrictive` leaves classification to the usual rules.
        assert!(is_single_license_restrictive(
            "GPL-3.0",
            &registry,
            &declare("GPL-3.0", None),
            false
        ));
    }

    #[test]
    fn test_registry_share_alike_only_restrictive_in_strict_mode() {
        // A share-alike license carrying no source-disclosure obligation is treated as
        // restrictive only under strict mode.
        let registry = registry_with(&[("CC-BY-SA-4.0", &["include-copyright", "same-license"])]);
        assert!(!is_license_restrictive(
            &Some("CC-BY-SA-4.0".to_string()),
            &registry,
            false
        ));
        assert!(is_license_restrictive(
            &Some("CC-BY-SA-4.0".to_string()),
            &registry,
            true
        ));
    }

    #[test]
    fn test_source_header_single_identifier() {
        assert_eq!(
            detect_license_from_source_header("// SPDX-License-Identifier: MIT\nfn main() {}"),
            Some("MIT".to_string())
        );
    }

    #[test]
    fn test_source_header_comment_styles() {
        // The marker is matched as a substring, so every comment style resolves.
        for header in [
            "# SPDX-License-Identifier: Apache-2.0",
            "/* SPDX-License-Identifier: Apache-2.0 */",
            " * SPDX-License-Identifier: Apache-2.0",
            "-- SPDX-License-Identifier: Apache-2.0",
            "<!-- SPDX-License-Identifier: Apache-2.0 -->",
        ] {
            assert_eq!(
                detect_license_from_source_header(header),
                Some("Apache-2.0".to_string()),
                "failed for header: {header}"
            );
        }
    }

    #[test]
    fn test_source_header_compound_expression() {
        // A compound tag flows through as the expression string, not a literal label.
        assert_eq!(
            detect_license_from_source_header("// SPDX-License-Identifier: (MIT OR Apache-2.0)"),
            Some("(MIT OR Apache-2.0)".to_string())
        );
        assert_eq!(
            detect_license_from_source_header(
                "/* SPDX-License-Identifier: GPL-2.0-only WITH Classpath-exception-2.0 */"
            ),
            Some("GPL-2.0-only WITH Classpath-exception-2.0".to_string())
        );
    }

    #[test]
    fn test_source_header_missing_tag() {
        assert_eq!(
            detect_license_from_source_header("fn main() {\n    println!(\"hello\");\n}"),
            None
        );
    }

    #[test]
    fn test_source_header_tag_outside_leading_region() {
        // A tag buried past the leading scan window must not match.
        let mut content = String::new();
        for i in 0..SOURCE_HEADER_SCAN_LINES + 5 {
            content.push_str(&format!("// filler line {i}\n"));
        }
        content.push_str("// SPDX-License-Identifier: MIT\n");
        assert_eq!(detect_license_from_source_header(&content), None);
    }

    #[test]
    fn test_source_header_rejects_prose_mention() {
        // The marker appearing in prose (no well-formed expression after it) is rejected
        // by strict SPDX parsing, so it doesn't produce a false match.
        assert_eq!(
            detect_license_from_source_header(
                "// see the SPDX-License-Identifier: header value for details"
            ),
            None
        );
    }

    #[test]
    fn test_detect_license_in_dir_source_header_fallback() {
        // No LICENSE file, but a source file carries an SPDX header.
        let dir = tempfile::tempdir().unwrap();
        fs::write(
            dir.path().join("lib.rs"),
            "// SPDX-License-Identifier: BSD-3-Clause\npub fn f() {}",
        )
        .unwrap();
        assert_eq!(
            detect_license_in_dir(dir.path()),
            Some("BSD-3-Clause".to_string())
        );
    }

    #[test]
    fn test_detect_license_in_dir_license_file_beats_header() {
        // A real license file always wins over a source header.
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("LICENSE"), "MIT License\n\nCopyright (c)").unwrap();
        fs::write(
            dir.path().join("lib.rs"),
            "// SPDX-License-Identifier: GPL-3.0-only\npub fn f() {}",
        )
        .unwrap();
        assert_eq!(detect_license_in_dir(dir.path()), Some("MIT".to_string()));
    }

    #[test]
    fn test_detect_license_in_dir_ignores_non_source_files() {
        // A header-like marker in a non-source file is not scanned.
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("notes.txt"), "SPDX-License-Identifier: MIT").unwrap();
        assert_eq!(detect_license_in_dir(dir.path()), None);
    }

    #[test]
    fn osi_api_answer_is_keyed_by_spdx_id() {
        // Shaped like the live answer: `approved` is false for long approved licenses.
        let answer = serde_json::json!([
            { "id": "curl", "spdx_id": "curl", "approved": true, "approval_date": "20260417" },
            { "id": "apache-2-0", "spdx_id": "Apache-2.0", "approved": false, "approval_date": "" },
            { "id": "epl-2-0", "spdx_id": "EPL-2.0", "approved": false, "approval_date": "20170810" },
            { "id": "mit", "spdx_id": "MIT" },
            { "id": "legacy-slug", "spdx_id": "" }
        ]);
        let map = osi_approved_from_api(answer.as_array().unwrap());
        for id in ["curl", "Apache-2.0", "EPL-2.0", "MIT"] {
            assert_eq!(map.get(id), Some(&OsiStatus::Approved), "{id}");
        }
        assert!(!map.contains_key("apache-2-0"));
        assert!(map.contains_key("legacy-slug"));
    }

    #[test]
    fn matrix_answers_lgpl_2_0_as_a_project_and_as_a_dependency() {
        // `normalize_license_id` answers the true SPDX id for the "Library" name, and it is shared
        // with every ecosystem: a matrix that only knows LGPL-2.1 reports a dependency `main`
        // accepted as Incompatible, so the matrix has to know 2.0 on both sides.
        let matrix = load_compatibility_matrix().unwrap();
        let row = matrix
            .get("LGPL-2.0")
            .expect("there has to be an LGPL-2_0 section next to LGPL-2_1");
        assert!(row.contains(&"LGPL-2.0".to_string()));
        assert!(row.contains(&"LGPL-2.1".to_string()));

        for project in ["GPL-3.0", "GPL-2.0", "AGPL-3.0", "LGPL-3.0", "LGPL-2.1"] {
            assert!(
                matrix[project].contains(&"LGPL-2.0".to_string()),
                "{project} lists LGPL-2.1 as compatible, so it has to list LGPL-2.0 too"
            );
        }
    }

    #[test]
    fn lgpl_2_0_is_compatible_with_gpl_3_0_and_with_itself() {
        assert_eq!(
            is_single_license_compatible("LGPL-2.0", "GPL-3.0", false),
            LicenseCompatibility::Compatible
        );
        assert_eq!(
            is_single_license_compatible("LGPL-2.0", "LGPL-2.0", false),
            LicenseCompatibility::Compatible
        );
        assert_eq!(
            normalize_license_id("GNU Library General Public License, version 2"),
            "LGPL-2.0"
        );
    }
}
