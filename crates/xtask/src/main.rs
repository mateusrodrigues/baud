//! `cargo xtask`: one entry point to build, test, format and lint the
//! workspace per target, and to run what CI runs. See `cargo xtask --help`.
//!
//! It only shells out to `cargo`. Targets name packages that may not exist
//! yet; those are skipped with a note so the same commands keep working as
//! crates land.

mod json;

use std::env;
use std::ffi::OsString;
use std::path::PathBuf;
use std::process::{Command, ExitCode};

const HELP: &str = "\
Usage: cargo xtask <COMMAND> [TARGET] [--check] [--features <FEATURES>]

Commands:
  build   Build the target's packages
  test    Run the target's tests
  fmt     Format the target's packages (--check: only check, change nothing)
  lint    Clippy on all targets of the target's packages, warnings denied
  ci      What CI runs: fmt --check on the whole workspace, then lint, then
          test, then the target's extra gates

Targets (default: all):
  server  baud-server, baud-proto, baud-osc, baud-auth, baud-private-file,
          baud-transport, baud-cli
  core    baud-client-core, baud-ffi, baud-vt, baud-proto
  render  baud-render (its GPU tests skip without an adapter unless
          BAUD_REQUIRE_GPU is set)
  linux   baud-gtk, the Linux app (needs the GTK 4 and libadwaita
          development files; its GPU test skips like render's)
  netsim  baud-netsim; ci adds the sync gates: the protocol prototype's
          (sync_bench --gate) and the real server's, on the local socket
          (server_gate) and over QUIC (server_gate --quic)
  all     the whole workspace; ci adds every target's gates

Options:
  --check                  With fmt: check formatting without changing files
  --features <FEATURES>    With build, test, lint and ci: features to enable,
                           passed to cargo as is (e.g. baud-server/ghostty);
                           not to the extra gates. Repeatable, as in cargo
  -h, --help               Print this help

Packages a target names that aren't in the workspace yet are skipped, with a
note on stderr.
";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Cmd {
    Build,
    Test,
    Fmt,
    Lint,
    Ci,
}

impl Cmd {
    fn parse(s: &str) -> Option<Cmd> {
        Some(match s {
            "build" => Cmd::Build,
            "test" => Cmd::Test,
            "fmt" => Cmd::Fmt,
            "lint" => Cmd::Lint,
            "ci" => Cmd::Ci,
            _ => return None,
        })
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Target {
    Server,
    Core,
    Render,
    Linux,
    Netsim,
    All,
}

impl Target {
    const EVERY: [Target; 6] = [
        Target::Server,
        Target::Core,
        Target::Render,
        Target::Linux,
        Target::Netsim,
        Target::All,
    ];

    fn name(self) -> &'static str {
        match self {
            Target::Server => "server",
            Target::Core => "core",
            Target::Render => "render",
            Target::Linux => "linux",
            Target::Netsim => "netsim",
            Target::All => "all",
        }
    }

    fn parse(s: &str) -> Option<Target> {
        Target::EVERY.into_iter().find(|t| t.name() == s)
    }

    /// The packages this target covers, or `None` for the whole workspace.
    fn packages(self) -> Option<&'static [&'static str]> {
        match self {
            Target::Server => Some(&[
                "baud-server",
                "baud-proto",
                "baud-osc",
                "baud-auth",
                "baud-private-file",
                "baud-transport",
                "baud-cli",
            ]),
            Target::Core => Some(&["baud-client-core", "baud-ffi", "baud-vt", "baud-proto"]),
            Target::Render => Some(&["baud-render"]),
            Target::Linux => Some(&["baud-gtk"]),
            Target::Netsim => Some(&["baud-netsim"]),
            Target::All => None,
        }
    }

    /// Extra checks `ci` runs after fmt, lint and test.
    fn gates(self) -> &'static [Gate] {
        match self {
            Target::Server | Target::Core | Target::Render | Target::Linux => &[],
            Target::Netsim | Target::All => &[SYNC_GATE, SERVER_SYNC_GATE, SERVER_QUIC_GATE],
        }
    }
}

struct Gate {
    name: &'static str,
    /// Skipped when this package isn't in the workspace.
    package: &'static str,
    args: &'static [&'static str],
}

const SYNC_GATE: Gate = Gate {
    name: "sync protocol gate (simulated LAN and 3G)",
    package: "baud-netsim",
    args: &[
        "run",
        "--release",
        "-p",
        "baud-netsim",
        "--example",
        "sync_bench",
        "--",
        "--gate",
    ],
};

const SERVER_SYNC_GATE: Gate = Gate {
    name: "server sync gate (baud-server over simulated LAN and 3G)",
    package: "baud-netsim",
    args: &[
        "run",
        "--release",
        "-p",
        "baud-netsim",
        "--example",
        "server_gate",
    ],
};

const SERVER_QUIC_GATE: Gate = Gate {
    name: "server sync gate over QUIC (baud-server's QUIC listener over simulated LAN and 3G)",
    package: "baud-netsim",
    args: &[
        "run",
        "--release",
        "-p",
        "baud-netsim",
        "--example",
        "server_gate",
        "--",
        "--quic",
    ],
};

#[derive(Debug, PartialEq, Eq)]
struct Args {
    cmd: Cmd,
    target: Target,
    check: bool,
    /// Each `--features`, in order, passed to cargo as is.
    features: Vec<String>,
}

/// `Ok(None)` means help was asked for.
fn parse_args(args: impl IntoIterator<Item = String>) -> Result<Option<Args>, String> {
    let mut cmd = None;
    let mut target = None;
    let mut check = false;
    let mut features = Vec::new();
    let mut args = args.into_iter();
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "-h" | "--help" | "help" if cmd.is_none() || arg.starts_with('-') => return Ok(None),
            "--check" => check = true,
            "--features" => features.push(feature_value(args.next())?),
            a if a.starts_with("--features=") => {
                features.push(feature_value(Some(a["--features=".len()..].to_string()))?);
            }
            a if a.starts_with('-') => return Err(format!("unknown option `{a}`")),
            a if cmd.is_none() => {
                cmd = Some(Cmd::parse(a).ok_or_else(|| format!("unknown command `{a}`"))?);
            }
            a if target.is_none() => {
                target = Some(Target::parse(a).ok_or_else(|| format!("unknown target `{a}`"))?);
            }
            a => return Err(format!("unexpected argument `{a}`")),
        }
    }
    let cmd = cmd.ok_or("missing command")?;
    if check && cmd != Cmd::Fmt {
        return Err("`--check` only applies to `fmt`".into());
    }
    if !features.is_empty() && cmd == Cmd::Fmt {
        return Err("`--features` doesn't apply to `fmt`".into());
    }
    Ok(Some(Args {
        cmd,
        target: target.unwrap_or(Target::All),
        check,
        features,
    }))
}

/// Checks one `--features` value: present, not empty, not another option.
fn feature_value(value: Option<String>) -> Result<String, String> {
    match value {
        Some(f) if !f.is_empty() && !f.starts_with('-') => Ok(f),
        Some(f) => Err(format!("`--features` needs a value, got `{f}`")),
        None => Err("`--features` needs a value".into()),
    }
}

fn main() -> ExitCode {
    let args = match parse_args(env::args().skip(1)) {
        Ok(Some(args)) => args,
        Ok(None) => {
            print!("{HELP}");
            return ExitCode::SUCCESS;
        }
        Err(e) => {
            eprintln!("xtask: {e}\nRun `cargo xtask --help` for usage.");
            return ExitCode::from(2);
        }
    };
    match run(&args) {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("xtask: error: {e}");
            ExitCode::FAILURE
        }
    }
}

fn run(args: &Args) -> Result<(), String> {
    let mut ws = Workspace::load()?;
    ws.features = args.features.clone();
    let scope = ws.scope(args.target);
    match args.cmd {
        Cmd::Build => ws.cargo_on(&scope, "build", &[]),
        Cmd::Test => ws.cargo_on(&scope, "test", &[]),
        Cmd::Fmt => ws.cargo_on(&scope, "fmt", if args.check { &["--check"] } else { &[] }),
        Cmd::Lint => ws.lint(&scope),
        Cmd::Ci => ws.ci(args.target, &scope),
    }
}

/// Which packages a command applies to.
enum Scope {
    Workspace,
    Packages(Vec<&'static str>),
    /// None of the target's packages exist yet.
    Empty,
}

struct Workspace {
    cargo: OsString,
    root: PathBuf,
    members: Vec<String>,
    /// Each passed as `--features` to every `cargo_on` command but `fmt`.
    features: Vec<String>,
}

impl Workspace {
    fn load() -> Result<Workspace, String> {
        // Set by `cargo run`; keeps the same toolchain for child commands.
        let cargo = env::var_os("CARGO").unwrap_or_else(|| "cargo".into());
        let out = Command::new(&cargo)
            .args(["metadata", "--no-deps", "--format-version", "1"])
            .current_dir(env!("CARGO_MANIFEST_DIR"))
            .output()
            .map_err(|e| format!("could not run `cargo metadata`: {e}"))?;
        if !out.status.success() {
            return Err(format!(
                "`cargo metadata` failed ({}):\n{}",
                out.status,
                String::from_utf8_lossy(&out.stderr)
            ));
        }
        let text = String::from_utf8(out.stdout)
            .map_err(|_| "`cargo metadata` printed invalid UTF-8".to_string())?;
        let meta = json::parse(&text)?;
        let root = meta
            .get("workspace_root")
            .and_then(json::Value::as_str)
            .ok_or("`cargo metadata` output has no workspace_root")?
            .into();
        // With --no-deps, `packages` is exactly the workspace members.
        let members = meta
            .get("packages")
            .and_then(json::Value::as_array)
            .ok_or("`cargo metadata` output has no packages")?
            .iter()
            .filter_map(|p| p.get("name").and_then(json::Value::as_str))
            .map(String::from)
            .collect();
        Ok(Workspace {
            cargo,
            root,
            members,
            features: Vec::new(),
        })
    }

    fn has(&self, package: &str) -> bool {
        self.members.iter().any(|m| m == package)
    }

    fn scope(&self, target: Target) -> Scope {
        let Some(wanted) = target.packages() else {
            return Scope::Workspace;
        };
        let mut present = Vec::new();
        for &p in wanted {
            if self.has(p) {
                present.push(p);
            } else {
                eprintln!(
                    "xtask: note: skipping {p} (target `{}`): not in the workspace yet",
                    target.name()
                );
            }
        }
        if present.is_empty() {
            Scope::Empty
        } else {
            Scope::Packages(present)
        }
    }

    /// `cargo <sub> <package selection> [--features ...] <rest>`, or a note
    /// if the scope is empty. `fmt` gets no `--features`.
    fn cargo_on(&self, scope: &Scope, sub: &str, rest: &[&str]) -> Result<(), String> {
        let mut args = vec![sub];
        match scope {
            // rustfmt spells "whole workspace" differently.
            Scope::Workspace => args.push(if sub == "fmt" { "--all" } else { "--workspace" }),
            Scope::Packages(pkgs) => {
                for &p in pkgs {
                    args.extend(["-p", p]);
                }
            }
            Scope::Empty => {
                eprintln!("xtask: note: no packages to run `cargo {sub}` on yet; skipping");
                return Ok(());
            }
        }
        if sub != "fmt" {
            for f in &self.features {
                args.extend(["--features", f]);
            }
        }
        args.extend(rest);
        self.cargo(&args)
    }

    fn lint(&self, scope: &Scope) -> Result<(), String> {
        self.cargo_on(scope, "clippy", &["--all-targets", "--", "-D", "warnings"])
    }

    fn ci(&self, target: Target, scope: &Scope) -> Result<(), String> {
        // Formatting is checked workspace-wide whatever the target: it takes
        // a second and leaves no file (xtask included) unchecked.
        step("fmt");
        self.cargo(&["fmt", "--all", "--check"])?;
        step("lint");
        self.lint(scope)?;
        step("test");
        self.cargo_on(scope, "test", &[])?;
        for gate in target.gates() {
            step(gate.name);
            if self.has(gate.package) {
                self.cargo(gate.args)?;
            } else {
                eprintln!(
                    "xtask: note: skipping {}: {} is not in the workspace yet",
                    gate.name, gate.package
                );
            }
        }
        Ok(())
    }

    fn cargo(&self, args: &[&str]) -> Result<(), String> {
        let shown = format!("cargo {}", args.join(" "));
        eprintln!("+ {shown}");
        let status = Command::new(&self.cargo)
            .args(args)
            .current_dir(&self.root)
            .status()
            .map_err(|e| format!("could not run `{shown}`: {e}"))?;
        if status.success() {
            Ok(())
        } else {
            Err(format!("`{shown}` failed ({status})"))
        }
    }
}

fn step(name: &str) {
    eprintln!("\nxtask: ==> {name}");
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(args: &[&str]) -> Result<Option<Args>, String> {
        parse_args(args.iter().map(|s| s.to_string()))
    }

    #[test]
    fn target_defaults_to_all() {
        assert_eq!(
            parse(&["lint"]),
            Ok(Some(Args {
                cmd: Cmd::Lint,
                target: Target::All,
                check: false,
                features: Vec::new(),
            }))
        );
    }

    #[test]
    fn parses_target_and_check_in_any_order() {
        let want = Ok(Some(Args {
            cmd: Cmd::Fmt,
            target: Target::Netsim,
            check: true,
            features: Vec::new(),
        }));
        assert_eq!(parse(&["fmt", "netsim", "--check"]), want);
        assert_eq!(parse(&["fmt", "--check", "netsim"]), want);
    }

    #[test]
    fn parses_features_both_spellings() {
        let want = Ok(Some(Args {
            cmd: Cmd::Ci,
            target: Target::Server,
            check: false,
            features: vec!["baud-server/ghostty".into()],
        }));
        assert_eq!(
            parse(&["ci", "server", "--features", "baud-server/ghostty"]),
            want
        );
        assert_eq!(
            parse(&["ci", "--features=baud-server/ghostty", "server"]),
            want
        );
    }

    #[test]
    fn keeps_every_features_flag_in_order() {
        let args = parse(&["test", "--features", "a", "--features=b c"])
            .unwrap()
            .unwrap();
        assert_eq!(args.features, ["a", "b c"]);
    }

    #[test]
    fn rejects_bad_features() {
        assert!(parse(&["ci", "server", "--features"]).is_err());
        assert!(parse(&["ci", "server", "--features", "--check"]).is_err());
        assert!(parse(&["ci", "server", "--features="]).is_err());
        assert!(parse(&["ci", "server", "--features=", "--features", "a"]).is_err());
        assert!(parse(&["ci", "server", "--features", "a", "--features="]).is_err());
        assert!(parse(&["fmt", "--features", "x"]).is_err());
    }

    #[test]
    fn help_anywhere() {
        assert_eq!(parse(&[]).unwrap_err(), "missing command");
        assert_eq!(parse(&["--help"]), Ok(None));
        assert_eq!(parse(&["help"]), Ok(None));
        assert_eq!(parse(&["ci", "core", "-h"]), Ok(None));
    }

    #[test]
    fn rejects_bad_input() {
        assert!(parse(&["deploy"]).is_err());
        assert!(parse(&["ci", "ios"]).is_err());
        assert!(parse(&["ci", "core", "extra"]).is_err());
        assert!(parse(&["lint", "--check"]).is_err());
        assert!(parse(&["test", "--release"]).is_err());
    }

    #[test]
    fn help_lists_every_target_and_package() {
        for t in Target::EVERY {
            assert!(HELP.contains(&format!("\n  {}", t.name())), "{}", t.name());
            for p in t.packages().unwrap_or_default() {
                assert!(HELP.contains(p), "{p}");
            }
        }
    }
}
