//! Manifests and lockfiles a scan found but could not read.
//!
//! An analyzer answers with a plain list, so a broken manifest and a project without dependencies
//! look the same to its caller. The files that could not be read are collected here instead.
//! [`check`] takes a file an analyzer is about to parse leniently or skip on error, [`record`] a
//! failure the caller already has. `parse_root` clears the list, runs the analyzers and names every
//! file on stderr with [`report`]; a run that has to be complete ends with [`ensure_none`].

use std::collections::BTreeMap;
use std::fmt::Display;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, MutexGuard, PoisonError};

use quick_xml::events::Event;
use quick_xml::reader::Reader;

use crate::debug::{FeludaError, FeludaResult};

/// Path to reason, for the scan that is running.
static FILES: Mutex<BTreeMap<PathBuf, String>> = Mutex::new(BTreeMap::new());

fn files() -> MutexGuard<'static, BTreeMap<PathBuf, String>> {
    FILES.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Forget what an earlier scan recorded. `feluda watch` runs many in one process.
pub fn reset() {
    files().clear();
}

/// Record that `path` could not be read. The first reason given for a file is kept.
pub fn record(path: &Path, reason: impl Display) {
    files()
        .entry(path.to_path_buf())
        .or_insert_with(|| one_line(&reason.to_string()));
}

/// Record `path` if its content can't be read or is not valid for its file type.
///
/// A missing file is not recorded: a solution may list a project that is not checked out.
pub fn check(path: &Path) {
    check_with_utf8_fallback(path, false);
}

/// Report unreadable content unless another parser decoded the file successfully.
/// Returns whether the UTF-8 read failed and the other parser's result is needed.
pub fn check_with_utf8_fallback(path: &Path, decoded_by_fallback: bool) -> bool {
    match fs::read_to_string(path) {
        Ok(content) => {
            if let Err(reason) = validate(path, &content) {
                record(path, reason);
            }
        }
        Err(err) if err.kind() == io::ErrorKind::NotFound => {}
        Err(err) if err.kind() == io::ErrorKind::InvalidData && decoded_by_fallback => return true,
        Err(err) => record(path, err),
    }
    false
}

/// Print one stderr line per recorded file.
pub fn report() {
    for (path, reason) in files().iter() {
        eprintln!(
            "❌ Could not read dependencies from {}: {reason}",
            path.display()
        );
    }
}

/// Fail if the scan could not read a file, for callers whose result would be wrong without it.
pub fn ensure_none() -> FeludaResult<()> {
    match files().len() {
        0 => Ok(()),
        count => Err(FeludaError::Parser(format!(
            "{count} dependency file(s) could not be read"
        ))),
    }
}

fn validate(path: &Path, content: &str) -> Result<(), String> {
    let conflict = content
        .lines()
        .position(|line| line.starts_with("<<<<<<< ") || line.starts_with(">>>>>>> "));
    if let Some(index) = conflict {
        return Err(format!("merge conflict marker at line {}", index + 1));
    }

    let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("");
    let extension = path.extension().and_then(|e| e.to_str()).unwrap_or("");
    match (name, extension) {
        ("Gemfile.lock", _) => validate_gemfile_lock(content),
        ("renv.lock" | "Pipfile.lock", _) | (_, "json") => {
            serde_json::from_str::<serde_json::Value>(content)
                .map(drop)
                .map_err(|e| e.to_string())
        }
        ("uv.lock", _) | (_, "toml") => toml::from_str::<toml::Value>(content)
            .map(drop)
            .map_err(|e| e.to_string()),
        (_, "xml" | "csproj" | "fsproj" | "vbproj" | "slnx" | "props") => validate_xml(content),
        _ => Ok(()),
    }
}

/// Bundler writes a `DEPENDENCIES` section after the gems, even when it is empty.
fn validate_gemfile_lock(content: &str) -> Result<(), String> {
    if content
        .lines()
        .any(|line| line.trim_end() == "DEPENDENCIES")
    {
        Ok(())
    } else {
        Err("no DEPENDENCIES section, the file looks cut off".to_string())
    }
}

/// The reader reports a wrong end tag but not an element that is still open at the end.
fn validate_xml(content: &str) -> Result<(), String> {
    let mut reader = Reader::from_str(content);
    let mut open: Vec<String> = Vec::new();
    let mut empty = true;
    loop {
        match reader.read_event() {
            Ok(Event::Start(tag)) => {
                empty = false;
                open.push(tag.name().as_ref().to_string());
            }
            Ok(Event::Empty(_)) => empty = false,
            Ok(Event::End(_)) => {
                open.pop();
            }
            Ok(Event::Eof) => break,
            Ok(_) => {}
            Err(err) => {
                let position = reader.error_position() as usize;
                let line = content
                    .bytes()
                    .take(position)
                    .filter(|b| *b == b'\n')
                    .count()
                    + 1;
                return Err(format!("{err} at line {line}"));
            }
        }
    }
    match open.last() {
        Some(tag) => Err(format!("<{tag}> is never closed, the file looks cut off")),
        None if empty => Err("no XML element in the file".to_string()),
        None => Ok(()),
    }
}

/// Join a multi-line error into one line, without the source excerpt TOML errors quote.
fn one_line(reason: &str) -> String {
    reason
        .lines()
        .map(str::trim)
        .filter(|line| {
            let excerpt = line.trim_start_matches(|c: char| c.is_ascii_digit());
            !line.is_empty() && *line != "Caused by:" && !excerpt.trim_start().starts_with('|')
        })
        .collect::<Vec<_>>()
        .join(": ")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn reason(name: &str, content: &str) -> String {
        validate(Path::new(name), content).expect_err(&format!("{name} was accepted: {content:?}"))
    }

    #[test]
    fn conflict_markers_are_found_in_every_format() {
        for name in [
            "package.json",
            "Cargo.toml",
            "pom.xml",
            "Gemfile.lock",
            "go.mod",
            "Gemfile",
        ] {
            assert_eq!(
                reason(name, "a\n<<<<<<< HEAD\nb\n=======\nc\n>>>>>>> topic\n"),
                "merge conflict marker at line 2"
            );
            // A half-resolved conflict leaves the last marker behind.
            assert_eq!(
                reason(name, "a\n>>>>>>> topic\n"),
                "merge conflict marker at line 2"
            );
        }
    }

    #[test]
    fn a_marker_inside_a_line_is_not_a_conflict() {
        let makefile = "all:\n\tcat <<<<<<< x\n# =======\n=======\n";
        assert_eq!(validate(Path::new("Makefile"), makefile), Ok(()));
    }

    #[test]
    fn xml_has_to_close_every_element() {
        assert_eq!(
            reason("pom.xml", "<project>\n  <dependencies>\n"),
            "<dependencies> is never closed, the file looks cut off"
        );
        assert!(reason("a.csproj", "<Project>\n  <PropertyGroup>\n</Project>").ends_with("line 3"));
        assert!(
            reason("a.csproj", "<Project>\n<PackageReference Include=\"New").ends_with("line 2")
        );
        assert_eq!(reason("a.slnx", ""), "no XML element in the file");
    }

    #[test]
    fn healthy_xml_is_accepted() {
        let bom_and_crlf = "\u{feff}<Project Sdk=\"Microsoft.NET.Sdk\">\r\n</Project>\r\n";
        let condition = "<Project><X Condition=\" '$(A)|$(B)' == 'c|d' And $(V) > 5 \">a &amp; &#169;</X><Y/></Project>";
        let doctype = "<?xml version=\"1.0\"?>\n<!DOCTYPE p [<!ENTITY v \"1\">]>\n<!-- a -- b --><p>&v;<![CDATA[<x>]]></p>\n";
        for content in [bom_and_crlf, condition, doctype, "<Solution/>"] {
            assert_eq!(
                validate(Path::new("a.csproj"), content),
                Ok(()),
                "{content}"
            );
        }
    }

    #[test]
    fn a_gemfile_lock_needs_its_dependencies_section() {
        let gems = "GEM\r\n  specs:\r\n    rake (13.0.6)\r\n\r\nPLATFORMS\r\n  ruby\r\n\r\n";
        assert!(reason("Gemfile.lock", gems).contains("no DEPENDENCIES section"));
        let complete = format!("{gems}DEPENDENCIES\r\n");
        assert_eq!(validate(Path::new("Gemfile.lock"), &complete), Ok(()));
    }

    #[test]
    fn an_error_is_flattened_without_its_source_excerpt() {
        let toml =
            "TOML parse error at line 10, column 1\n   |\n10 | <<<<<<< HEAD\n   | ^\ninvalid key\n";
        assert_eq!(
            one_line(toml),
            "TOML parse error at line 10, column 1: invalid key"
        );
        let cargo = "failed to parse manifest at `/p/Cargo.toml`\n\nCaused by:\n  no targets\n";
        assert_eq!(
            one_line(cargo),
            "failed to parse manifest at `/p/Cargo.toml`: no targets"
        );
    }
}
