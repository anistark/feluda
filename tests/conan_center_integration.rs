//! Conan Center v2 recipe resolution must work end-to-end against a local stub server with no
//! network access (#356).
//!
//! Exercises:
//! 1. Single restrictive license (`readline/8.1.2` -> `GPL-3.0-only`) causing `--fail-on-restrictive`
//!    to exit with status 1.
//! 2. Multi-license tuple (`cairo/1.18.0` -> `LGPL-2.1-only AND MPL-1.1`) reporting every license.
//! 3. Transitive dependencies declared via `self.requires(...)`, respecting `default_options`:
//!    enabled-by-default (`termcap/1.3.1`, `zlib/1.3.1`) and settings-gated (`xorg/system`) deps
//!    are reported, while off-by-default options (`ncurses/6.4`, `wolfssl/5.6.6`, `libpsl/0.21.1`)
//!    are skipped.
//! 4. A missing package/version returning `Unknown license (conan: ...)`.
//! 5. Trailing-slash `FELUDA_CONAN_ENDPOINT` normalization (no `//` in paths) and in-process
//!    recipe caching (no duplicate fetches between transitive walk and license lookup).
//! 6. Versions computed by the recipe (#371): `{self.version}` is replaced with the version of the
//!    package, and any other computed version is reported as `Unknown` without a request.
//! 7. A version range and `{self.version}` together: the recipe gets the version that the range
//!    resolves to, not the range.

use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::thread;

use serde_json::Value;

const READLINE_RECIPE: &str = r#"from conan import ConanFile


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

const TERMCAP_RECIPE: &str = r#"from conan import ConanFile


class TermcapConan(ConanFile):
    name = "termcap"
    license = "GPL-2.0-or-later"
    default_options = {
        "with_zlib": True,
        "with_wolfssl": False,
        "with_libpsl": False,
    }

    def requirements(self):
        if self.options.with_zlib:
            self.requires("zlib/1.3.1")
        if self.options.with_wolfssl:
            self.requires("wolfssl/5.6.6")
        if self.options.get_safe("with_libpsl"):
            self.requires("libpsl/0.21.1")
        if self.settings.os == "Linux":
            self.requires("xorg/system")
"#;

const ZLIB_RECIPE: &str = r#"from conan import ConanFile


class ZlibConan(ConanFile):
    name = "zlib"
    license = "Zlib"
"#;

const XORG_SYSTEM_RECIPE: &str = r#"from conan import ConanFile


class XorgConan(ConanFile):
    name = "xorg"
    license = "MIT"
"#;

const CAIRO_RECIPE: &str = r#"from conan import ConanFile


class CairoConan(ConanFile):
    name = "cairo"
    license = ("LGPL-2.1-only", "MPL-1.1")
"#;

const OATPP_OPENSSL_RECIPE: &str = r#"from conan import ConanFile


class OatppOpensslConan(ConanFile):
    name = "oatpp-openssl"
    license = "Apache-2.0"
    default_options = {
        "with_magnum": True,
        "with_corrade": False,
    }

    def requirements(self):
        self.requires(f"oatpp/{self.version}", transitive_headers=True)
        if self.options.with_magnum:
            self.requires("magnum/{}".format(self.version))
        if self.options.with_corrade:
            self.requires(f"corrade/{self.version}")
"#;

const OATPP_RECIPE: &str = r#"from conan import ConanFile


class OatppConan(ConanFile):
    name = "oatpp"
    license = "Apache-2.0"
"#;

const MAGNUM_RECIPE: &str = r#"from conan import ConanFile


class MagnumConan(ConanFile):
    name = "magnum"
    license = "MIT"

    def requirements(self):
        bx_version = self.conan_data["bx_version_mapping"][self.version]
        self.requires(f"bx/{bx_version}")
"#;

const SPDLOG_RECIPE: &str = r#"from conan import ConanFile


class SpdlogConan(ConanFile):
    name = "spdlog"
    license = "MIT"

    def requirements(self):
        fmt_version = self.conan_data["fmt_version_mapping"][self.version]
        self.requires(f"fmt/{fmt_version}", transitive_headers=True, transitive_libs=True)
        self.requires("bx/1.18.0")
"#;

const BX_RECIPE: &str = r#"from conan import ConanFile


class BxConan(ConanFile):
    name = "bx"
    license = "BSD-2-Clause"
"#;

struct ConanStub {
    base: String,
}

impl ConanStub {
    fn start() -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").expect("failed to bind Conan stub");
        let base = format!(
            "http://{}",
            listener.local_addr().expect("stub has no local addr")
        );

        thread::spawn(move || {
            for stream in listener.incoming().flatten() {
                serve(stream);
            }
        });

        Self { base }
    }
}

fn serve(mut stream: TcpStream) {
    let mut reader = BufReader::new(stream.try_clone().expect("failed to clone stub stream"));
    let mut request_line = String::new();
    if reader.read_line(&mut request_line).is_err() {
        return;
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

    let path = request_line.split_whitespace().nth(1).unwrap_or("");
    let (status, content_type, body) = if path.contains("//") {
        ("404 Not Found", "text/plain", "")
    } else {
        match path {
            "/v2/conans/readline/8.1.2/_/_/latest" => (
                "200 OK",
                "application/json",
                r#"{"revision":"1111111111111111"}"#,
            ),
            "/v2/conans/readline/8.1.2/_/_/revisions/1111111111111111/files/conanfile.py" => {
                ("200 OK", "text/plain", READLINE_RECIPE)
            }
            "/v2/conans/termcap/1.3.1/_/_/latest" => (
                "200 OK",
                "application/json",
                r#"{"revision":"2222222222222222"}"#,
            ),
            "/v2/conans/termcap/1.3.1/_/_/revisions/2222222222222222/files/conanfile.py" => {
                ("200 OK", "text/plain", TERMCAP_RECIPE)
            }
            "/v2/conans/zlib/1.3.1/_/_/latest" => (
                "200 OK",
                "application/json",
                r#"{"revision":"3333333333333333"}"#,
            ),
            "/v2/conans/zlib/1.3.1/_/_/revisions/3333333333333333/files/conanfile.py" => {
                ("200 OK", "text/plain", ZLIB_RECIPE)
            }
            "/v2/conans/xorg/system/_/_/latest" => (
                "200 OK",
                "application/json",
                r#"{"revision":"4444444444444444"}"#,
            ),
            "/v2/conans/xorg/system/_/_/revisions/4444444444444444/files/conanfile.py" => {
                ("200 OK", "text/plain", XORG_SYSTEM_RECIPE)
            }
            "/v2/conans/cairo/1.18.0/_/_/latest" => (
                "200 OK",
                "application/json",
                r#"{"revision":"5555555555555555"}"#,
            ),
            "/v2/conans/cairo/1.18.0/_/_/revisions/5555555555555555/files/conanfile.py" => {
                ("200 OK", "text/plain", CAIRO_RECIPE)
            }
            "/v2/conans/search?q=oatpp-openssl/*" => (
                "200 OK",
                "application/json",
                r#"{"results":["oatpp-openssl/1.2.5","oatpp-openssl/1.3.0","oatpp-openssl/2.0.0"]}"#,
            ),
            "/v2/conans/oatpp-openssl/1.3.0/_/_/latest" => (
                "200 OK",
                "application/json",
                r#"{"revision":"6666666666666666"}"#,
            ),
            "/v2/conans/oatpp-openssl/1.3.0/_/_/revisions/6666666666666666/files/conanfile.py" => {
                ("200 OK", "text/plain", OATPP_OPENSSL_RECIPE)
            }
            "/v2/conans/oatpp/1.3.0/_/_/latest" => (
                "200 OK",
                "application/json",
                r#"{"revision":"7777777777777777"}"#,
            ),
            "/v2/conans/oatpp/1.3.0/_/_/revisions/7777777777777777/files/conanfile.py" => {
                ("200 OK", "text/plain", OATPP_RECIPE)
            }
            "/v2/conans/magnum/1.3.0/_/_/latest" => (
                "200 OK",
                "application/json",
                r#"{"revision":"8888888888888888"}"#,
            ),
            "/v2/conans/magnum/1.3.0/_/_/revisions/8888888888888888/files/conanfile.py" => {
                ("200 OK", "text/plain", MAGNUM_RECIPE)
            }
            "/v2/conans/spdlog/1.14.1/_/_/latest" => (
                "200 OK",
                "application/json",
                r#"{"revision":"9999999999999999"}"#,
            ),
            "/v2/conans/spdlog/1.14.1/_/_/revisions/9999999999999999/files/conanfile.py" => {
                ("200 OK", "text/plain", SPDLOG_RECIPE)
            }
            "/v2/conans/bx/1.18.0/_/_/latest" => (
                "200 OK",
                "application/json",
                r#"{"revision":"aaaaaaaaaaaaaaaa"}"#,
            ),
            "/v2/conans/bx/1.18.0/_/_/revisions/aaaaaaaaaaaaaaaa/files/conanfile.py" => {
                ("200 OK", "text/plain", BX_RECIPE)
            }
            _ => ("404 Not Found", "text/plain", ""),
        }
    };

    let _ = write!(
        stream,
        "HTTP/1.1 {status}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    let _ = stream.flush();
}

fn conan_project(root: &Path, requires: &[&str]) -> PathBuf {
    let project = root.join("conan-project");
    fs::create_dir_all(&project).expect("failed to create project dir");
    let mut contents = String::from("[requires]\n");
    for req in requires {
        contents.push_str(req);
        contents.push('\n');
    }
    fs::write(project.join("conanfile.txt"), contents).expect("failed to write conanfile.txt");
    project
}

fn run_feluda(home: &Path, project: &Path, stub: &ConanStub, extra_args: &[&str]) -> Output {
    let stats = home.join("requests.json");
    Command::new(env!("CARGO_BIN_EXE_feluda"))
        .args([
            "--path",
            project.to_str().expect("project path is not UTF-8"),
        ])
        .arg("--json")
        .args(extra_args)
        .env("HOME", home)
        .env("XDG_CACHE_HOME", home.join("cache"))
        .env("FELUDA_CLEARLYDEFINED_ENABLED", "false")
        // Trailing slash verifies the endpoint is normalized before joining `/v2/...`.
        .env("FELUDA_CONAN_ENDPOINT", format!("{}/", stub.base))
        .env("FELUDA_REQUEST_STATS", &stats)
        .output()
        .expect("failed to run feluda binary")
}

fn parse_report(output: &Output) -> Vec<Value> {
    let stdout = String::from_utf8_lossy(&output.stdout);
    serde_json::from_str(stdout.trim())
        .unwrap_or_else(|e| panic!("feluda emitted invalid JSON: {e}\n{stdout}"))
}

fn find_entry<'a>(entries: &'a [Value], name: &str) -> &'a Value {
    entries
        .iter()
        .find(|entry| entry["name"] == name)
        .unwrap_or_else(|| panic!("missing dependency {name:?} in report: {entries:#?}"))
}

#[test]
fn conan_center_v2_resolves_licenses_transitives_and_exits_on_restrictive() {
    let stub = ConanStub::start();
    let dir = tempfile::tempdir().expect("failed to create temp dir");
    let home = dir.path().join("home");
    fs::create_dir_all(&home).expect("failed to create home dir");
    let project = conan_project(
        dir.path(),
        &["readline/8.1.2", "cairo/1.18.0", "nonexistent/9.9.9"],
    );

    let output = run_feluda(&home, &project, &stub, &["--fail-on-restrictive"]);

    assert_eq!(
        output.status.code(),
        Some(1),
        "expected exit code 1 for GPL-3.0-only readline\nstdout: {}\nstderr: {}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );

    let entries = parse_report(&output);

    let readline = find_entry(&entries, "readline");
    assert_eq!(readline["license"], "GPL-3.0-only");
    assert_eq!(readline["is_restrictive"], true);

    let termcap = find_entry(&entries, "termcap");
    assert_eq!(termcap["version"], "1.3.1");
    assert_eq!(termcap["license"], "GPL-2.0-or-later");
    assert_eq!(termcap["is_restrictive"], true);

    // Enabled-by-default option (`with_zlib: True`) is resolved.
    let zlib = find_entry(&entries, "zlib");
    assert_eq!(zlib["version"], "1.3.1");
    assert_eq!(zlib["license"], "Zlib");

    // Non-numeric Conan version (`xorg/system`) under a non-option condition (`self.settings.os`)
    // is kept and resolves through Conan Center v2.
    let xorg = find_entry(&entries, "xorg");
    assert_eq!(xorg["version"], "system");
    assert_eq!(xorg["license"], "MIT");

    // Off-by-default options (`with_library == "curses"`, `with_wolfssl: False`,
    // `get_safe("with_libpsl")`) are skipped.
    for skipped in ["ncurses", "wolfssl", "libpsl"] {
        assert!(
            entries.iter().all(|entry| entry["name"] != skipped),
            "expected off-by-default dependency {skipped:?} to be skipped: {entries:#?}"
        );
    }

    // Multi-license recipe reports every declared license.
    let cairo = find_entry(&entries, "cairo");
    assert_eq!(cairo["license"], "LGPL-2.1-only AND MPL-1.1");

    // Missing package remains Unknown.
    let missing = find_entry(&entries, "nonexistent");
    assert_eq!(missing["license"], "Unknown license (conan: nonexistent)");

    // Recipe cache prevents double-fetching between transitive resolution and license lookup:
    // 5 existing packages * 2 requests (/latest + /conanfile.py) + 1 missing package * 1 (/latest) = 11.
    let stats_text = fs::read_to_string(home.join("requests.json")).expect("missing request stats");
    let stats: Value = serde_json::from_str(&stats_text).expect("invalid request stats JSON");
    assert_eq!(
        stats["hosts"]["127.0.0.1"]["requests"].as_u64(),
        Some(11),
        "unexpected stub request tally: {stats:#?}"
    );
    assert!(
        stats["hosts"].get("center2.conan.io").is_none()
            && stats["hosts"].get("conan.io").is_none(),
        "expected no requests to public Conan Center: {stats:#?}"
    );
}

#[test]
fn conan_dependencies_with_a_computed_version_are_reported() {
    let stub = ConanStub::start();
    // The version of `bx` must not depend on which recipe is read first.
    for requires in [
        ["oatpp-openssl/1.3.0", "spdlog/1.14.1"],
        ["spdlog/1.14.1", "oatpp-openssl/1.3.0"],
    ] {
        let dir = tempfile::tempdir().expect("failed to create temp dir");
        let home = dir.path().join("home");
        fs::create_dir_all(&home).expect("failed to create home dir");
        let project = conan_project(dir.path(), &requires);

        let output = run_feluda(&home, &project, &stub, &[]);
        let entries = parse_report(&output);

        for (name, version, license) in [
            ("oatpp-openssl", "1.3.0", "Apache-2.0"),
            ("oatpp", "1.3.0", "Apache-2.0"),
            ("magnum", "1.3.0", "MIT"),
            ("spdlog", "1.14.1", "MIT"),
            ("fmt", "Unknown", "Unknown license (conan: fmt)"),
            // `magnum` computes the version of `bx`, and `spdlog` names it.
            ("bx", "1.18.0", "BSD-2-Clause"),
        ] {
            let entry = find_entry(&entries, name);
            assert_eq!(entry["version"], version, "{name}");
            assert_eq!(entry["license"], license, "{name}");
        }
        // `corrade` is behind an option that is off by default.
        assert_eq!(entries.len(), 6, "unexpected report: {entries:#?}");

        // 5 packages with a known version * 2 requests, and none about `fmt`.
        let stats_text =
            fs::read_to_string(home.join("requests.json")).expect("missing request stats");
        let stats: Value = serde_json::from_str(&stats_text).expect("invalid request stats JSON");
        assert_eq!(
            stats["hosts"]["127.0.0.1"]["requests"].as_u64(),
            Some(10),
            "unexpected stub request tally: {stats:#?}"
        );
    }
}

#[test]
fn conan_computed_version_uses_the_version_that_a_range_resolves_to() {
    let stub = ConanStub::start();
    let dir = tempfile::tempdir().expect("failed to create temp dir");
    let home = dir.path().join("home");
    fs::create_dir_all(&home).expect("failed to create home dir");
    let project = conan_project(dir.path(), &["oatpp-openssl/[>=1.2 <2]"]);

    let output = run_feluda(&home, &project, &stub, &[]);
    let entries = parse_report(&output);

    for (name, version, license) in [
        ("oatpp-openssl", "1.3.0", "Apache-2.0"),
        ("oatpp", "1.3.0", "Apache-2.0"),
        ("magnum", "1.3.0", "MIT"),
    ] {
        let entry = find_entry(&entries, name);
        assert_eq!(entry["version"], version, "{name}");
        assert_eq!(entry["license"], license, "{name}");
    }
}

#[test]
fn computed_versions_in_the_project_conanfile_py_are_reported() {
    let stub = ConanStub::start();
    let dir = tempfile::tempdir().expect("failed to create temp dir");
    let home = dir.path().join("home");
    let project = dir.path().join("conan-project");
    fs::create_dir_all(&home).expect("failed to create home dir");
    fs::create_dir_all(&project).expect("failed to create project dir");
    fs::write(
        project.join("conanfile.py"),
        r#"from conan import ConanFile


class App(ConanFile):
    version = "1.3.0"

    def requirements(self):
        self.requires(f"oatpp/{self.version}")
        self.requires(f"fmt/{FMT_VERSION}")
        self.requires("magnum/{}".format(MAGNUM_VERSION))
        self.requires("spdlog/1.14.1")
"#,
    )
    .expect("failed to write conanfile.py");

    let output = run_feluda(&home, &project, &stub, &[]);
    let entries = parse_report(&output);

    for (name, version, license) in [
        ("oatpp", "1.3.0", "Apache-2.0"),
        ("fmt", "Unknown", "Unknown license (conan: fmt)"),
        ("magnum", "Unknown", "Unknown license (conan: magnum)"),
        ("spdlog", "1.14.1", "MIT"),
        ("bx", "1.18.0", "BSD-2-Clause"),
    ] {
        let entry = find_entry(&entries, name);
        assert_eq!(entry["version"], version, "{name}");
        assert_eq!(entry["license"], license, "{name}");
    }
    assert_eq!(entries.len(), 5, "unexpected report: {entries:#?}");
}
