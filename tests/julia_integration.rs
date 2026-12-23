//! A Julia project is read from its `Manifest.toml`, and each package's license from where Pkg
//! installed it.
//!
//! The fixture is a project whose manifest pins one registered package (installed in a depot named
//! by `JULIA_DEPOT_PATH`, under the slug Pkg would give it), one developed package tracked by
//! `path`, a standard library (read from a Julia installation named by `JULIA_BINDIR`), and the
//! project itself, as a Julia 1.12 workspace manifest lists it. All but the project are
//! dependencies to report. Every license resolves from disk, so the run needs no network for them.

use std::fs;
use std::path::Path;
use std::process::Command;

use serde_json::Value;

const MIT: &str = "Copyright (c) 2013 Someone\n\n\
Permission is hereby granted, free of charge, to any person obtaining a copy of this software and \
associated documentation files (the \"Software\"), to deal in the Software without restriction, \
including without limitation the rights to use, copy, modify, merge, publish, distribute, \
sublicense, and/or sell copies of the Software, and to permit persons to whom the Software is \
furnished to do so, subject to the following conditions:\n\n\
The above copyright notice and this permission notice shall be included in all copies or \
substantial portions of the Software.\n";

const PROJECT: &str = r#"name = "Demo"
uuid = "b5165c06-39ae-4ed7-9627-2c79a3782e75"
version = "0.1.0"

[deps]
AliasTables = "66dad0bd-aa9a-41b7-9441-69ab47430ed8"
Dates = "ade2ca70-3891-5945-98fb-dc099432e06a"
Helper = "11111111-2222-3333-4444-555555555555"
"#;

const MANIFEST: &str = r#"julia_version = "1.12.0"
manifest_format = "2.0"

[[deps.AliasTables]]
git-tree-sha1 = "9876e1e164b144ca45e9e3198d0b689cadfed9ff"
uuid = "66dad0bd-aa9a-41b7-9441-69ab47430ed8"
version = "1.1.3"

[[deps.Dates]]
uuid = "ade2ca70-3891-5945-98fb-dc099432e06a"
version = "1.11.0"

[[deps.Demo]]
deps = ["AliasTables", "Dates", "Helper"]
path = "."
uuid = "b5165c06-39ae-4ed7-9627-2c79a3782e75"
version = "0.1.0"

[[deps.Helper]]
path = "dev/Helper"
uuid = "11111111-2222-3333-4444-555555555555"
version = "0.2.0"
"#;

const APACHE: &str = "                                 Apache License\n\
                           Version 2.0, January 2004\n\
                        http://www.apache.org/licenses/\n\n\
   TERMS AND CONDITIONS FOR USE, REPRODUCTION, AND DISTRIBUTION\n";

fn fixture(root: &Path) {
    let project = root.join("project");
    fs::create_dir_all(project.join("dev/Helper")).unwrap();
    fs::write(project.join("Project.toml"), PROJECT).unwrap();
    fs::write(project.join("Manifest.toml"), MANIFEST).unwrap();
    fs::write(project.join("LICENSE"), MIT).unwrap();
    fs::write(project.join("dev/Helper/LICENSE"), APACHE).unwrap();
    fs::write(
        project.join("dev/Helper/Project.toml"),
        "name = \"Helper\"\nuuid = \"11111111-2222-3333-4444-555555555555\"\n",
    )
    .unwrap();

    // `Base.version_slug` of AliasTables' UUID and tree hash.
    let installed = root.join("depot/packages/AliasTables/N6kwW");
    fs::create_dir_all(&installed).unwrap();
    fs::write(installed.join("License.md"), MIT).unwrap();

    fs::create_dir_all(root.join("julia/bin")).unwrap();
    fs::create_dir_all(root.join("julia/share/julia/stdlib/v1.12/Dates")).unwrap();
}

#[test]
fn julia_manifest_licenses_resolve_from_the_depot() {
    let root = tempfile::tempdir().unwrap();
    fixture(root.path());

    let output = Command::new(env!("CARGO_BIN_EXE_feluda"))
        .args(["--path"])
        .arg(root.path().join("project"))
        .args(["--language", "julia", "--json"])
        .env("HOME", root.path())
        .env("XDG_CACHE_HOME", root.path().join("cache"))
        .env("JULIA_DEPOT_PATH", root.path().join("depot"))
        .env("JULIA_BINDIR", root.path().join("julia/bin"))
        .env("PATH", root.path().join("julia/bin"))
        .env("FELUDA_CLEARLYDEFINED_ENABLED", "false")
        .output()
        .expect("failed to run feluda binary");

    assert!(
        output.status.success(),
        "feluda exited with {:?}\nstderr: {}",
        output.status.code(),
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    let entries: Vec<Value> = serde_json::from_str(stdout.trim())
        .unwrap_or_else(|e| panic!("feluda emitted invalid JSON: {e}\n{stdout}"));

    let mut found: Vec<(String, String, String)> = entries
        .iter()
        .map(|entry| {
            (
                entry["name"].as_str().unwrap_or_default().to_string(),
                entry["version"].as_str().unwrap_or_default().to_string(),
                entry["license"].as_str().unwrap_or_default().to_string(),
            )
        })
        .collect();
    found.sort();

    assert_eq!(
        found,
        [
            ("AliasTables".into(), "1.1.3".into(), "MIT".into()),
            ("Dates".into(), "1.11.0".into(), "MIT".into()),
            ("Helper".into(), "0.2.0".into(), "Apache-2.0".into()),
        ]
    );
}
