//! A manifest or lockfile that can't be read is named on stderr and fails a gated run (#326).
//!
//! The report alone can't tell a broken project from one without dependencies, so these tests look
//! at what surrounds it: the stderr line, the exit code and whether an SBOM was written. Fixtures
//! resolve locally or declare nothing, and requests go to a port that refuses them, so no test
//! needs the network.

use std::fs;
use std::io::{Seek, Write};
use std::path::Path;
use std::process::{Command, Output};

use serde_json::Value;

const COULD_NOT_READ: &str = "❌ Could not read dependencies from ";

const CARGO_TOML: &str = "[package]\nname = \"app\"\nversion = \"0.1.0\"\nedition = \"2021\"\nlicense = \"MIT\"\n\n[dependencies]\n";
const PACKAGE_JSON: &str = "{\n  \"name\": \"app\",\n  \"version\": \"1.0.0\",\n  \"dependencies\": {\n    \"left-pad\": \"1.3.0\"\n  }\n}\n";
const PYPROJECT_TOML: &str = "[project]\nname = \"app\"\nversion = \"0.1.0\"\ndependencies = [\n  \"requests==2.28.1\",\n]\n";
const RENV_LOCK: &str = "{\n  \"R\": {\"Version\": \"4.3.0\"},\n  \"Packages\": {\n    \"digest\": {\n      \"Package\": \"digest\",\n      \"Version\": \"0.6.33\"\n    }\n  }\n}\n";
const VCPKG_JSON: &str = "{\n  \"name\": \"app\",\n  \"dependencies\": [\n    \"fmt\"\n  ]\n}\n";
const CSPROJ: &str = "<Project Sdk=\"Microsoft.NET.Sdk\">\n  <ItemGroup>\n    <PackageReference Include=\"Newtonsoft.Json\" Version=\"13.0.1\" />\n  </ItemGroup>\n</Project>\n";
const POM_XML: &str = "<project>\n  <modelVersion>4.0.0</modelVersion>\n  <dependencies>\n    <dependency>\n      <groupId>junit</groupId>\n      <artifactId>junit</artifactId>\n      <version>4.13</version>\n    </dependency>\n  </dependencies>\n</project>\n";
const GEMFILE_LOCK: &str = "GEM\n  remote: https://rubygems.org/\n  specs:\n    rake (13.0.6)\n    rspec (3.12.0)\n\nPLATFORMS\n  ruby\n\nDEPENDENCIES\n  rake\n  rspec\n\nBUNDLED WITH\n   2.4.10\n";

/// Each manifest with the text one of its dependency lines starts at.
const MANIFESTS: [(&str, &str, &str); 8] = [
    ("Cargo.toml", CARGO_TOML, "[dependencies]"),
    ("package.json", PACKAGE_JSON, "    \"left-pad\""),
    ("pyproject.toml", PYPROJECT_TOML, "  \"requests"),
    ("renv.lock", RENV_LOCK, "      \"Version\": \"0.6"),
    ("vcpkg.json", VCPKG_JSON, "    \"fmt\""),
    ("app.csproj", CSPROJ, "    <PackageReference"),
    ("pom.xml", POM_XML, "      <artifactId>"),
    ("Gemfile.lock", GEMFILE_LOCK, "    rspec (3"),
];

fn write(root: &Path, files: &[(&str, &str)]) {
    for (name, content) in files {
        let path = root.join(name);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, content).unwrap();
    }
}

fn project(files: &[(&str, &str)]) -> tempfile::TempDir {
    let temp = tempfile::tempdir().unwrap();
    write(temp.path(), files);
    temp
}

/// `content` with the line that starts with `line` left as an unresolved merge conflict.
fn with_conflict(content: &str, line: &str) -> String {
    let start = content.find(line).unwrap();
    let end = start + content[start..].find('\n').unwrap() + 1;
    let (before, ours, after) = (&content[..start], &content[start..end], &content[end..]);
    format!("{before}<<<<<<< HEAD\n{ours}=======\n{ours}>>>>>>> topic\n{after}")
}

fn command(root: &Path, args: &[&str]) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_feluda"));
    command
        .env("FELUDA_CLEARLYDEFINED_ENABLED", "false")
        .env("HTTPS_PROXY", "http://127.0.0.1:9")
        .current_dir(root)
        .args(args);
    command
}

fn feluda(root: &Path, args: &[&str]) -> Output {
    command(root, args).output().expect("failed to run feluda")
}

/// The files named on stderr, each with its reason.
fn unread(output: &Output) -> Vec<String> {
    String::from_utf8_lossy(&output.stderr)
        .lines()
        .filter_map(|line| line.strip_prefix(COULD_NOT_READ))
        .map(str::to_string)
        .collect()
}

/// `file` is named exactly once, whatever the flags, and only a gated run fails on it.
fn assert_fails_on(root: &Path, file: &str) {
    for (args, code) in [
        (&["--json"][..], 0),
        (&["--json", "--fail-on-restrictive"], 1),
        (&["--json", "--fail-on-incompatible"], 1),
    ] {
        let output = feluda(root, args);
        let lines = unread(&output);
        assert_eq!(lines.len(), 1, "{file} {args:?}: {lines:?}");
        let (path, reason) = lines[0].split_once(": ").unwrap();
        assert!(Path::new(path).ends_with(file), "{file}: {}", lines[0]);
        assert!(!reason.is_empty(), "{file} is named without a reason");
        assert_eq!(output.status.code(), Some(code), "{file} {args:?}");
    }
}

/// Nothing is named and the gates pass.
fn assert_clean(root: &Path, file: &str) {
    let output = feluda(
        root,
        &["--json", "--fail-on-restrictive", "--fail-on-incompatible"],
    );
    assert_eq!(unread(&output), Vec::<String>::new(), "{file}");
    assert!(output.status.success(), "{file}: {output:?}");
}

#[test]
fn a_manifest_with_conflict_markers_is_reported() {
    for (name, content, line) in MANIFESTS {
        let temp = project(&[(name, &with_conflict(content, line)), ("src/main.rs", "")]);
        assert_fails_on(temp.path(), name);
    }
}

/// These are read line by line, so there is no syntax error to notice a broken one by.
#[test]
fn a_manifest_without_a_strict_syntax_is_reported() {
    for name in [
        "go.mod",
        "go.work",
        "requirements.txt",
        "Makefile",
        "conanfile.txt",
        "build.gradle",
        "DESCRIPTION",
        "Gemfile",
    ] {
        let temp = project(&[(name, "<<<<<<< HEAD\n=======\n>>>>>>> topic\n")]);
        assert_fails_on(temp.path(), name);

        fs::write(temp.path().join(name), b"caf\xe9\n").unwrap();
        assert_fails_on(temp.path(), name);
    }
}

#[test]
fn a_manifest_cut_off_partway_is_reported() {
    for (name, content, line) in MANIFESTS {
        let cut = &content[..content.find(line).unwrap() + line.len() - 1];
        let temp = project(&[(name, cut), ("src/main.rs", "")]);
        assert_fails_on(temp.path(), name);
    }
}

/// The TOML parser and cargo both explain themselves over several lines.
#[test]
fn a_reason_is_kept_on_one_line() {
    for (name, content) in [
        ("pyproject.toml", "[project\n"),
        ("Cargo.toml", "[package\n"),
    ] {
        let temp = project(&[(name, content), ("src/main.rs", "")]);
        let output = feluda(temp.path(), &["--json"]);
        let stderr = String::from_utf8_lossy(&output.stderr);
        // A spinner may follow, which starts by clearing its line.
        let (_, after) = stderr.split_once(COULD_NOT_READ).unwrap();
        let reason = after.split('\x1b').next().unwrap();
        assert_eq!(reason.lines().count(), 1, "{reason}");
    }
}

#[test]
fn a_rust_project_without_cargo_is_reported() {
    let temp = project(&[
        ("Cargo.toml", CARGO_TOML),
        ("src/main.rs", "fn main() {}\n"),
        ("bin/README", "nothing to run in here\n"),
    ]);
    let output = command(temp.path(), &["--fail-on-restrictive"])
        .env("PATH", temp.path().join("bin"))
        .env_remove("CARGO")
        .output()
        .unwrap();

    let lines = unread(&output);
    assert_eq!(lines.len(), 1, "{lines:?}");
    assert!(lines[0].contains("Cargo.toml: failed to start `cargo metadata`"));
    assert_eq!(output.status.code(), Some(1));
}

/// A healthy project of each language that declares no dependencies, in the shapes the checks
/// could trip over: a byte order mark, Windows line endings, an empty file where that is valid.
#[test]
fn a_healthy_project_without_dependencies_passes() {
    let csproj = "\u{feff}<Project Sdk=\"Microsoft.NET.Sdk\">\r\n</Project>\r\n";
    let gemfile_lock = "GEM\r\n  specs:\r\n\r\nPLATFORMS\r\n  ruby\r\n\r\nDEPENDENCIES\r\n";
    for (name, content) in [
        ("Cargo.toml", CARGO_TOML),
        ("package.json", "{\"name\": \"app\"}"),
        ("go.mod", "module example.com/app\n\ngo 1.22\n"),
        ("go.work", "go 1.22\n"),
        ("requirements.txt", ""),
        ("Pipfile.lock", "{}"),
        ("pyproject.toml", ""),
        ("Makefile", "all:\n\t@echo hi\n"),
        ("configure.ac", "AC_INIT([app], [1.0])\n"),
        ("vcpkg.json", "{\"name\": \"app\"}"),
        ("conanfile.txt", "[requires]\n"),
        ("CMakeLists.txt", "project(app)\n"),
        ("MODULE.bazel", "module(name = \"app\")\n"),
        ("pom.xml", "<project/>"),
        ("build.gradle", "plugins { id 'java' }\n"),
        ("app.csproj", csproj),
        ("app.slnx", "<Solution/>"),
        ("renv.lock", "{\"Packages\": {}}"),
        ("DESCRIPTION", "Package: app\nVersion: 1.0\n"),
        ("Gemfile.lock", gemfile_lock),
        ("Gemfile", "source 'https://rubygems.org'\n"),
        ("Project.toml", "[deps]\n"),
    ] {
        let temp = project(&[(name, content), ("src/main.rs", "fn main() {}\n")]);
        assert_clean(temp.path(), name);
    }
}

/// A Node project whose one dependency resolves from `node_modules`, next to a broken `renv.lock`.
fn node_next_to_broken_r() -> tempfile::TempDir {
    project(&[
        ("LICENSE", "MIT License\n\nPermission is hereby granted, free of charge, to any person obtaining a copy of this software and associated documentation files\n"),
        ("package.json", PACKAGE_JSON),
        ("node_modules/left-pad/package.json", "{\"name\": \"left-pad\", \"version\": \"1.3.0\", \"license\": \"MIT\"}"),
        ("renv.lock", &with_conflict(RENV_LOCK, "      \"Version\": \"0.6")),
    ])
}

#[test]
fn a_healthy_project_is_still_reported_next_to_a_broken_one() {
    let temp = node_next_to_broken_r();
    assert_fails_on(temp.path(), "renv.lock");

    let json = feluda(temp.path(), &["--json", "--fail-on-restrictive"]);
    let entries: Vec<Value> = serde_json::from_slice(&json.stdout).unwrap();
    assert!(entries.iter().any(|e| e["name"] == "left-pad"));

    let yaml = feluda(temp.path(), &["--yaml", "--fail-on-restrictive"]);
    let entries: Vec<Value> = serde_yaml::from_slice(&yaml.stdout).unwrap();
    assert!(entries.iter().any(|e| e["name"] == "left-pad"));

    let args = ["--ci-format", "jenkins", "--output-file", "junit.xml"];
    let ci = feluda(
        temp.path(),
        &[&args[..], &["--fail-on-restrictive"]].concat(),
    );
    assert_eq!(ci.status.code(), Some(1));
    assert!(temp.path().join("junit.xml").exists());

    // Only what the run was asked to scan counts.
    let node_only = ["--language", "node", "--fail-on-restrictive"];
    let output = feluda(temp.path(), &node_only);
    assert_eq!(unread(&output), Vec::<String>::new());
    assert!(output.status.success());
}

#[test]
fn no_sbom_is_written_without_a_project_it_could_not_read() {
    let temp = node_next_to_broken_r();
    let files = || fs::read_dir(temp.path()).unwrap().count();
    let before = files();
    for args in [
        &["sbom", "--output", "sbom"][..],
        &["sbom", "spdx", "--output", "sbom"],
        &["sbom", "cyclonedx", "--output", "sbom"],
        &["sbom", "spdx"],
    ] {
        let output = feluda(temp.path(), args);
        assert_eq!(unread(&output).len(), 1, "{args:?}");
        assert_eq!(output.status.code(), Some(1), "{args:?}");
        assert!(output.stdout.is_empty(), "{args:?}: {output:?}");
        assert_eq!(files(), before, "{args:?} wrote a file");
    }

    fs::remove_file(temp.path().join("renv.lock")).unwrap();
    let output = feluda(temp.path(), &["sbom", "--output", "sbom"]);
    assert!(output.status.success(), "{output:?}");
    assert!(temp.path().join("sbom.spdx.json").exists());
    assert!(temp.path().join("sbom.cyclonedx.json").exists());
}

#[test]
fn no_notice_is_written_without_a_project_it_could_not_read() {
    let temp = node_next_to_broken_r();
    let files = || fs::read_dir(temp.path()).unwrap().count();
    let before = files();
    // The menu reads its answer from stdin: 1 is NOTICE.
    let generate = || {
        let mut answer = tempfile::tempfile().unwrap();
        answer.write_all(b"1\n").unwrap();
        answer.rewind().unwrap();
        command(temp.path(), &["generate"])
            .stdin(answer)
            .output()
            .expect("failed to run feluda")
    };

    let output = generate();
    assert_eq!(unread(&output).len(), 1, "{output:?}");
    assert_eq!(output.status.code(), Some(1), "{output:?}");
    assert!(output.stdout.is_empty(), "{output:?}");
    assert_eq!(files(), before, "generate wrote a file");

    fs::remove_file(temp.path().join("renv.lock")).unwrap();
    let output = generate();
    assert!(output.status.success(), "{output:?}");
    let notice = fs::read_to_string(temp.path().join("NOTICE")).unwrap();
    assert!(notice.contains("left-pad"), "{notice}");
}

#[test]
fn a_broken_julia_file_is_reported_and_prevents_sbom() {
    let julia_project = ("Project.toml", "[deps]\n");
    for (file, broken) in [
        ("Project.toml", "[deps\n"),
        ("JuliaProject.toml", "[deps\n"),
        ("Manifest.toml", "manifest_format = \"2.0"),
        ("JuliaManifest.toml", "<<<<<<< HEAD\n"),
        ("Manifest-v1.11.toml", "[[deps.Example]\n"),
    ] {
        let temp = project(&[julia_project]);
        assert_clean(temp.path(), julia_project.0);

        fs::write(temp.path().join(file), broken).unwrap();
        assert_fails_on(temp.path(), file);

        let output = feluda(temp.path(), &["sbom", "--output", "sbom"]);
        let lines = unread(&output);
        assert_eq!(lines.len(), 1, "{file}: {lines:?}");
        let (path, _) = lines[0].split_once(": ").unwrap();
        assert!(Path::new(path).ends_with(file));
        assert_eq!(output.status.code(), Some(1), "{file}");
        assert!(output.stdout.is_empty(), "{file}: {output:?}");
        assert!(!temp.path().join("sbom.spdx.json").exists());
        assert!(!temp.path().join("sbom.cyclonedx.json").exists());
    }
}

#[test]
fn a_broken_julia_workspace_root_is_reported_for_a_member_without_a_manifest() {
    let manifest = "julia_version = \"1.12.0\"\nmanifest_format = \"2.0\"\n\n[deps]\n";
    let healthy = "[deps]\n[workspace]\nprojects = [\"docs\"]\n";
    let temp = project(&[
        ("Project.toml", healthy),
        ("Manifest.toml", manifest),
        ("docs/Project.toml", "[deps]\n"),
    ]);
    let member = temp.path().join("docs");
    assert_clean(&member, "Project.toml");

    let broken = healthy.replacen("[deps]", "[deps", 1);
    write(temp.path(), &[("Project.toml", &broken)]);
    assert_fails_on(&member, "Project.toml");
    let root = fs::canonicalize(temp.path()).unwrap().join("Project.toml");
    let lines = unread(&feluda(&member, &["--json"]));
    assert!(
        lines[0].starts_with(&format!("{}: ", root.display())),
        "{lines:?}"
    );
}

#[test]
fn a_broken_nested_julia_workspace_is_reported_when_only_the_root_has_a_manifest() {
    let manifest = "julia_version = \"1.12.0\"\nmanifest_format = \"2.0\"\n\n[deps]\n";
    let healthy = "[deps]\n[workspace]\nprojects = [\"sub\"]\n";
    let temp = project(&[
        (
            "Project.toml",
            "[deps]\n[workspace]\nprojects = [\"mid\"]\n",
        ),
        ("Manifest.toml", manifest),
        ("mid/Project.toml", healthy),
        ("mid/sub/Project.toml", "[deps]\n"),
    ]);
    let member = temp.path().join("mid/sub");
    assert_clean(&member, "Project.toml");

    let broken = healthy.replacen("[deps]", "[deps", 1);
    write(temp.path(), &[("mid/Project.toml", &broken)]);
    assert_fails_on(&member, "Project.toml");
    let mid = fs::canonicalize(temp.path().join("mid")).unwrap();
    let lines = unread(&feluda(&member, &["--json"]));
    assert_eq!(lines.len(), 1, "{lines:?}");
    assert!(
        lines[0].starts_with(&format!("{}: ", mid.join("Project.toml").display())),
        "{lines:?}"
    );
}

#[test]
fn a_broken_parent_julia_project_is_ignored_without_a_manifest_there_or_above() {
    let temp = project(&[
        ("Project.toml", "[deps]\n"),
        ("mid/Project.toml", "[deps\n"),
        ("mid/sub/Project.toml", "[deps]\n"),
    ]);
    assert_clean(&temp.path().join("mid/sub"), "Project.toml");
}

#[test]
fn a_broken_parent_julia_project_is_ignored_when_the_project_has_a_manifest() {
    let manifest = "julia_version = \"1.12.0\"\nmanifest_format = \"2.0\"\n\n[deps]\n";
    let temp = project(&[
        ("Project.toml", "[deps\n"),
        ("Manifest.toml", manifest),
        ("docs/Project.toml", "[deps]\n"),
        ("docs/Manifest.toml", manifest),
    ]);
    assert_clean(&temp.path().join("docs"), "Project.toml");
}

#[test]
fn nested_requirements_are_relative_to_the_including_file_without_uv() {
    let temp = project(&[
        (
            "requirements.txt",
            "--index-url https://example.invalid\n-r deps/base.txt  # shared\n",
        ),
        (
            "deps/base.txt",
            "feluda-base==1.0\n--requirement packages.txt\n",
        ),
        (
            "deps/packages.txt",
            "-r ../requirements.txt\n--no-index\nfeluda-nested==2.0\n",
        ),
    ]);
    let output = command(temp.path(), &["--json"])
        .env("PATH", temp.path())
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    assert!(unread(&output).is_empty(), "{output:?}");
    let report: Vec<Value> = serde_json::from_slice(&output.stdout).unwrap();
    let mut names: Vec<_> = report
        .iter()
        .map(|row| row["name"].as_str().unwrap())
        .collect();
    names.sort_unstable();
    assert_eq!(names, ["feluda-base", "feluda-nested"]);
}

#[test]
fn an_unreadable_requirements_include_is_named_and_fails_the_gates() {
    let temp = project(&[
        (
            "requirements.txt",
            "--requirement=deps/base.txt\n-r deps/./base.txt\n",
        ),
        ("deps/base.txt", "<<<<<<< HEAD\n=======\n>>>>>>> topic\n"),
    ]);
    for (args, code) in [
        (&["--json"][..], 0),
        (&["--json", "--fail-on-restrictive"], 1),
        (&["--json", "--fail-on-incompatible"], 1),
    ] {
        let output = command(temp.path(), args)
            .env("PATH", temp.path())
            .output()
            .unwrap();
        let lines = unread(&output);
        assert_eq!(lines.len(), 1, "{args:?}: {lines:?}");
        let (path, reason) = lines[0].split_once(": ").unwrap();
        assert!(Path::new(path).ends_with("deps/base.txt"));
        assert!(reason.contains("merge conflict"));
        assert_eq!(output.status.code(), Some(code), "{args:?}");
    }
}

#[test]
fn a_missing_requirements_include_is_required() {
    let temp = project(&[("requirements.txt", "-r missing.txt\n")]);
    let output = command(temp.path(), &["--json", "--fail-on-restrictive"])
        .env("PATH", temp.path())
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(1));
    let lines = unread(&output);
    assert_eq!(lines.len(), 1);
    assert!(lines[0].contains("missing.txt: "));
}

#[cfg(unix)]
fn project_with_uv() -> tempfile::TempDir {
    use std::os::unix::fs::PermissionsExt;

    let temp = project(&[
        (
            "bin/uv",
            "#!/bin/sh\n[ \"$*\" = 'pip compile --quiet requirements.txt' ] || exit 1\nprintf '%s\\n' '--no-index' 'feluda-fixture==1.0'\n",
        ),
        ("bin/python3", "#!/bin/sh\nprintf '%s\\n' ./site-packages\n"),
        ("site-packages/feluda_fixture.dist-info/METADATA", "License: MIT\n"),
    ]);
    for tool in ["uv", "python3"] {
        let path = temp.path().join("bin").join(tool);
        fs::set_permissions(path, fs::Permissions::from_mode(0o755)).unwrap();
    }
    temp
}

#[test]
fn remote_requirements_include_without_uv_is_reported() {
    let temp = project(&[
        ("requirements.txt", "-r deps/base.txt\n"),
        (
            "deps/base.txt",
            "--requirement=https://example.invalid/remote.txt\n",
        ),
    ]);
    for (args, code) in [
        (&["--json"][..], 0),
        (&["--json", "--fail-on-incompatible"], 1),
        (&["sbom", "--output", "sbom"], 1),
    ] {
        let output = command(temp.path(), args)
            .env("PATH", temp.path())
            .output()
            .unwrap();
        let lines = unread(&output);
        assert_eq!(lines.len(), 1, "{args:?}: {output:?}");
        let (path, reason) = lines[0].split_once(": ").unwrap();
        assert!(Path::new(path).ends_with("deps/base.txt"));
        assert!(reason.contains("remote"));
        assert_eq!(output.status.code(), Some(code), "{args:?}");
    }
    assert!(!temp.path().join("sbom.spdx.json").exists());
    assert!(!temp.path().join("sbom.cyclonedx.json").exists());
}

#[test]
fn non_utf8_comment_does_not_hide_requirements() {
    let temp = project(&[]);
    fs::write(
        temp.path().join("requirements.txt"),
        b"# caf\xe9\nfeluda-fixture==1.0\n",
    )
    .unwrap();
    let output = command(temp.path(), &["--json"])
        .env("PATH", temp.path())
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    let lines = unread(&output);
    assert_eq!(lines.len(), 1);
    assert!(lines[0].contains("requirements.txt: "));
    let report: Vec<Value> = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(report.len(), 1);
    assert_eq!(report[0]["name"], "feluda-fixture");
}

#[cfg(unix)]
#[test]
fn compiled_includes_do_not_require_a_literal_local_path() {
    let temp = project_with_uv();
    write(
        temp.path(),
        &[
            ("deps/base.txt", "feluda-fixture==1.0\n"),
            ("my base.txt", "feluda-fixture==1.0\n"),
        ],
    );
    for include in [
        r"${REQDIR}/base.txt",
        r"my\ base.txt",
        "https://example.invalid/remote.txt",
    ] {
        write(
            temp.path(),
            &[("requirements.txt", &format!("-r {include}\n"))],
        );
        for args in [
            &["--json", "--fail-on-restrictive"][..],
            &["sbom", "--output", "sbom"],
        ] {
            let output = command(temp.path(), args)
                .env("PATH", temp.path().join("bin"))
                .env("REQDIR", "deps")
                .output()
                .unwrap();
            assert!(unread(&output).is_empty(), "{include}: {output:?}");
            assert!(output.status.success(), "{include}: {output:?}");
        }
    }
}

#[cfg(unix)]
#[test]
fn utf16_requirements_are_reported_only_when_uv_cannot_resolve_them() {
    check_utf16_requirements("requirements.txt");
    check_utf16_requirements("base.txt");
}

#[cfg(unix)]
fn check_utf16_requirements(file: &str) {
    let temp = project_with_uv();
    let bytes: Vec<u8> = "\u{feff}feluda-fixture==1.0\r\n"
        .encode_utf16()
        .flat_map(u16::to_le_bytes)
        .collect();
    if file != "requirements.txt" {
        write(temp.path(), &[("requirements.txt", "-r base.txt\n")]);
    }
    fs::write(temp.path().join(file), bytes).unwrap();

    let args = ["--json", "--fail-on-restrictive", "--fail-on-incompatible"];
    let without_uv = command(temp.path(), &args)
        .env("PATH", temp.path())
        .output()
        .unwrap();
    assert_eq!(without_uv.status.code(), Some(1));
    let lines = unread(&without_uv);
    assert_eq!(lines.len(), 1);
    assert!(lines[0].contains(&format!("{file}: ")));

    let with_uv = command(temp.path(), &args)
        .env("PATH", temp.path().join("bin"))
        .output()
        .unwrap();
    assert!(unread(&with_uv).is_empty(), "{with_uv:?}");
    assert!(with_uv.status.success(), "{with_uv:?}");
    let report: Vec<Value> = serde_json::from_slice(&with_uv.stdout).unwrap();
    assert_eq!(report.len(), 1);
    assert_eq!(report[0]["name"], "feluda-fixture");
    assert_eq!(report[0]["license"], "MIT");
}

#[test]
fn a_broken_workspace_member_is_reported() {
    let npm_root = "{\"name\": \"root\", \"workspaces\": [\"packages/*\"]}";
    let uv_root = "[project]\nname = \"root\"\n\n[tool.uv.workspace]\nmembers = [\"packages/*\"]\n";
    let solution = "<Solution>\n  <Project Path=\"packages/a/a.csproj\" />\n  <Project Path=\"packages/gone/gone.csproj\" />\n</Solution>\n";
    for (root, content, member, healthy) in [
        ("package.json", npm_root, "packages/a/package.json", "{}"),
        ("pyproject.toml", uv_root, "packages/a/pyproject.toml", ""),
        ("app.slnx", solution, "packages/a/a.csproj", "<Project/>"),
        (
            "go.work",
            "use ./packages/a\n",
            "packages/a/go.mod",
            "module a\n",
        ),
    ] {
        // `packages/b` is no member of anything, and `gone.csproj` is missing rather than broken.
        let temp = project(&[(root, content), (member, healthy), ("packages/b/x", "")]);
        assert_clean(temp.path(), root);

        write(temp.path(), &[(member, "<<<<<<< HEAD\n")]);
        assert_fails_on(temp.path(), member);
    }
}

#[test]
fn a_broken_lockfile_is_reported() {
    let package_json = ("package.json", "{\"name\": \"app\"}");
    let pyproject_toml = ("pyproject.toml", "[project]\nname = \"app\"\n");
    for (manifest, lockfile, healthy) in [
        (
            package_json,
            "package-lock.json",
            "{\n\"packages\": {}\n}\n",
        ),
        (package_json, "yarn.lock", "# yarn lockfile v1\n"),
        (package_json, "pnpm-lock.yaml", "lockfileVersion: '9.0'\n"),
        (pyproject_toml, "uv.lock", "version = 1\n"),
    ] {
        let temp = project(&[manifest, (lockfile, healthy)]);
        assert_clean(temp.path(), lockfile);

        let first_line = healthy.lines().next().unwrap();
        write(
            temp.path(),
            &[(lockfile, &with_conflict(healthy, first_line))],
        );
        assert_fails_on(temp.path(), lockfile);
    }
}

#[test]
fn a_broken_central_packages_props_is_reported() {
    let csproj = "<Project Sdk=\"Microsoft.NET.Sdk\">\n  <PropertyGroup><TargetFramework>net8.0</TargetFramework></PropertyGroup>\n  <ItemGroup><PackageReference Include=\"Newtonsoft.Json\" /></ItemGroup>\n</Project>\n";
    let props = "<Project>\n  <PropertyGroup><ManagePackageVersionsCentrally>true</ManagePackageVersionsCentrally></PropertyGroup>\n  <ItemGroup><PackageVersion Include=\"Newtonsoft.Json\" Version=\"13.0.1\" /></ItemGroup>\n</Project>\n";
    let props_cut = &props[..props.find("<PackageVersion").unwrap() + 10];

    // No Directory.Packages.props: works as before.
    let none = project(&[("app.csproj", csproj)]);
    assert_clean(none.path(), "app.csproj");

    // Same directory: healthy is clean, conflict markers and truncated XML fail.
    let same = project(&[("app.csproj", csproj), ("Directory.Packages.props", props)]);
    assert_clean(same.path(), "Directory.Packages.props");

    write(
        same.path(),
        &[(
            "Directory.Packages.props",
            &with_conflict(props, "  <ItemGroup>"),
        )],
    );
    assert_fails_on(same.path(), "Directory.Packages.props");

    write(same.path(), &[("Directory.Packages.props", props_cut)]);
    assert_fails_on(same.path(), "Directory.Packages.props");

    // Parent directory: nearest broken file is reported.
    let parent = project(&[
        ("src/app.csproj", csproj),
        ("Directory.Packages.props", props),
    ]);
    assert_clean(&parent.path().join("src"), "Directory.Packages.props");

    write(
        parent.path(),
        &[(
            "Directory.Packages.props",
            &with_conflict(props, "  <ItemGroup>"),
        )],
    );
    assert_fails_on(&parent.path().join("src"), "Directory.Packages.props");

    // Nearest Directory.Packages.props shadows a broken one further up.
    let shadowed = project(&[
        ("outer/inner/app.csproj", csproj),
        ("outer/inner/Directory.Packages.props", props),
        (
            "outer/Directory.Packages.props",
            &with_conflict(props, "  <ItemGroup>"),
        ),
    ]);
    assert_clean(
        &shadowed.path().join("outer/inner"),
        "Directory.Packages.props",
    );

    // Project references using `..` resolve to the same broken parent file and report it once.
    let app_with_refs = "<Project Sdk=\"Microsoft.NET.Sdk\">\n  <PropertyGroup><TargetFramework>net8.0</TargetFramework></PropertyGroup>\n  <ItemGroup>\n    <ProjectReference Include=\"..\\Lib\\Lib.csproj\" />\n    <ProjectReference Include=\"..\\Core\\Core.csproj\" />\n  </ItemGroup>\n</Project>\n";
    let refs = project(&[
        ("src/App/App.csproj", app_with_refs),
        ("src/Lib/Lib.csproj", csproj),
        ("src/Core/Core.csproj", csproj),
        (
            "src/Directory.Packages.props",
            &with_conflict(props, "  <ItemGroup>"),
        ),
    ]);
    assert_fails_on(&refs.path().join("src/App"), "Directory.Packages.props");
}
