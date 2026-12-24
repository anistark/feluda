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

/// A package that is not installed anywhere is read from the tarball the package server serves
/// for its tree hash, as in CI where nothing has been instantiated.
#[test]
fn julia_package_not_installed_is_read_from_the_package_server() {
    use std::io::{Read, Write};
    use std::net::TcpListener;
    use std::sync::{Arc, Mutex};

    const UUID: &str = "22222222-3333-4444-5555-666666666666";
    const TREE: &str = "0123456789abcdef0123456789abcdef01234567";

    let mut tar = tar::Builder::new(Vec::new());
    for (path, content) in [("Project.toml", "name = \"Remote\"\n"), ("LICENSE", APACHE)] {
        let mut header = tar::Header::new_gnu();
        header.set_size(content.len() as u64);
        header.set_mode(0o644);
        header.set_cksum();
        tar.append_data(&mut header, path, content.as_bytes())
            .unwrap();
    }
    let mut gzip = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
    gzip.write_all(&tar.into_inner().unwrap()).unwrap();
    let body = gzip.finish().unwrap();

    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let server = format!("http://{}", listener.local_addr().unwrap());
    let requested = Arc::new(Mutex::new(Vec::new()));
    let seen = Arc::clone(&requested);
    std::thread::spawn(move || {
        for mut stream in listener.incoming().flatten() {
            let mut request = [0u8; 2048];
            let read = stream.read(&mut request).unwrap_or(0);
            let line = String::from_utf8_lossy(&request[..read])
                .lines()
                .next()
                .unwrap_or_default()
                .to_string();
            seen.lock().unwrap().push(line);
            let _ = write!(
                stream,
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                body.len()
            );
            let _ = stream.write_all(&body);
        }
    });

    let root = tempfile::tempdir().unwrap();
    let project = root.path().join("project");
    fs::create_dir_all(&project).unwrap();
    fs::write(
        project.join("Project.toml"),
        format!("name = \"App\"\n[deps]\nRemote = \"{UUID}\"\n"),
    )
    .unwrap();
    fs::write(
        project.join("Manifest.toml"),
        format!(
            "julia_version = \"1.12.0\"\nmanifest_format = \"2.0\"\n\n\
             [[deps.Remote]]\ngit-tree-sha1 = \"{TREE}\"\nuuid = \"{UUID}\"\nversion = \"1.2.3\"\n"
        ),
    )
    .unwrap();

    let output = Command::new(env!("CARGO_BIN_EXE_feluda"))
        .args(["--path"])
        .arg(&project)
        .args(["--language", "julia", "--json"])
        .env("HOME", root.path())
        .env("XDG_CACHE_HOME", root.path().join("cache"))
        .env("JULIA_DEPOT_PATH", root.path().join("depot"))
        .env("JULIA_PKG_SERVER", &server)
        .env("FELUDA_CLEARLYDEFINED_ENABLED", "false")
        .output()
        .expect("failed to run feluda binary");
    assert!(
        output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );

    let entries: Vec<Value> = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(entries.len(), 1);
    assert_eq!(entries[0]["name"], "Remote");
    assert_eq!(entries[0]["license"], "Apache-2.0");
    assert_eq!(
        *requested.lock().unwrap(),
        [format!("GET /package/{UUID}/{TREE} HTTP/1.1")]
    );
}
