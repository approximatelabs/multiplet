//! Exercise the public installer's locking, dispatch, hold safety, and checksum handling.
use regex::Regex;
use std::{fs, path::Path, process::Command};

const INSTALL: &str = include_str!("../../../install.sh");

fn function(name: &str) -> &str {
    let start = INSTALL.find(&format!("\n{name}()")).unwrap() + 1;
    let end = INSTALL[start..].find("\n}\n").unwrap() + start + 2;
    &INSTALL[start..end]
}

#[test]
fn installer_excludes_a_second_installer_while_platform_updates_can_finish() {
    let dir = tempfile::tempdir().unwrap();
    fs::create_dir(dir.path().join("platform")).unwrap();
    fs::write(dir.path().join("platform.json"), "{}").unwrap();
    let body = r#"
lock_installer
{
    test ! -e /proc/self/fd/8
    # A concurrent installer must still be excluded for the entire switch.
    if bash -ec 'flock() { command flock -n "$@"; }; eval "$LOCK"; lock_installer'; then exit 1; else test "$?" = 1; fi
    # Platform writers lock $ROOT, which must remain unlocked while $ROOT/platform is locked.
    flock -n "$ROOT" true
} 8<&-
"#;
    assert!(INSTALL.contains("} 8<&-"));
    let lock = function("lock_installer");
    let output = Command::new("timeout")
        .args(["5", "bash", "-ec", &format!("{lock}\n{body}")])
        .env("LOCK", lock)
        .env("ROOT", dir.path())
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "status {}: {}",
        output.status,
        String::from_utf8_lossy(&output.stderr)
    );
}

#[test]
fn node_install_and_live_upgrade_select_their_runtime_without_python_or_sqlite3() {
    // No Python/uv or raw sqlite3 queries in install.sh.
    assert!(!Regex::new(r"\b(?:python[0-9.]*|uv|uvx|sqlite3)\b")
        .unwrap()
        .is_match(INSTALL));
    // No stale `multiplet pause` hint.
    assert!(!INSTALL.contains("multiplet pause"));
    assert!(INSTALL.contains("multiplet stop"));
    // Reads SERVICE_USER and CONTROL_ROOT from platform.json.
    assert!(INSTALL.contains("SERVICE_USER=$(sudo jq -r"));
    assert!(INSTALL.contains("CONTROL_ROOT=$(sudo jq -r"));
    // Checks both is-enabled and is-active for multiplet-console.
    assert!(INSTALL.contains("systemctl is-enabled --quiet multiplet-console || systemctl is-active --quiet multiplet-console"));

    let tmp = tempfile::tempdir().unwrap();
    let capture = tmp.path().join("args");
    let deploy = function("node_deploy");
    let body = format!(
        r#"sudo() {{ printf '%s\n' "$@"; }}
{deploy}
node_deploy "$@""#
    );
    for (args, suffix) in [
        (vec!["--to", "abcd"], ""),
        (vec!["--live", "--to", "abcd"], "--live\n"),
    ] {
        let result = Command::new("bash")
            .args(["-ec", &body, "bash"])
            .args(args)
            .env("ROOT", "/node")
            .env("NODE_INSTALL_LOG", &capture)
            .status()
            .unwrap();
        assert!(result.success());
        assert_eq!(
            fs::read_to_string(&capture).unwrap(),
            format!("-n\n--\n/node/releases/abcd/bin/release-tree\nswitch-upgrade\n/node\nabcd\n{suffix}")
        );
    }
}

#[test]
fn the_admin_token_crosses_stdin_and_downloaded_installers_are_checksum_pinned() {
    let login = Regex::new(r#"sudo cat "\$CONTROL_ROOT/admin.token" \| /usr/local/bin/multiplet login "\$API_URL" --no-verify"#).unwrap();
    assert!(login.is_match(INSTALL));
    assert!(!INSTALL.contains(r#""$TOKEN""#));
    assert!(!Regex::new(r"curl[^\n|]*\|\s*(ba)?sh\b")
        .unwrap()
        .is_match(INSTALL));
    assert!(Regex::new(r"\nRUSTUP_SHA256=[0-9a-f]{64}\b")
        .unwrap()
        .is_match(INSTALL));
    assert!(Regex::new(r#"fetch_pinned "https://static\.rust-lang\.org/rustup/archive/\$RUSTUP_VERSION/x86_64-unknown-linux-gnu/rustup-init" \\\s+"\$RUSTUP_SHA256""#).unwrap().is_match(INSTALL));
}

/// Write an executable script from a child process. Written here, its open write handle
/// could be inherited by a fork in another test thread until that child execs, and running
/// the script then fails with ETXTBSY (text file busy); the child's handle dies with it.
fn write_executable(path: &Path, script: &str) {
    use std::io::Write as _;
    let mut child = Command::new("sh")
        .args(["-c", "cat > \"$1\" && chmod 755 \"$1\"", "sh"])
        .arg(path)
        .stdin(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    child.stdin.take().unwrap().write_all(script.as_bytes()).unwrap();
    assert!(child.wait().unwrap().success(), "could not write {}", path.display());
}

#[test]
fn a_download_with_the_wrong_sha_is_removed() {
    let tmp = tempfile::tempdir().unwrap();
    let curl = tmp.path().join("curl");
    write_executable(&curl, "#!/bin/sh\nwhile [ \"$1\" != -o ]; do shift; done\nprintf payload > \"$2\"\n");
    let path =
        std::env::join_paths([tmp.path(), Path::new("/usr/bin"), Path::new("/bin")]).unwrap();
    let output = tmp.path().join("download");
    let command = format!(
        "{}\nfetch_pinned ignored \"$1\" \"$2\"",
        function("fetch_pinned")
    );
    for (sha, ok) in [
        (
            "239f59ed55e737c77147cf55ad0c1b030b6d7ee748a7426952f9b852d5a935e5",
            true,
        ),
        (
            "0000000000000000000000000000000000000000000000000000000000000000",
            false,
        ),
    ] {
        let run = Command::new("bash")
            .args(["-ec", &command, "sh", sha])
            .arg(&output)
            .env("PATH", &path)
            .output()
            .unwrap();
        assert_eq!(run.status.success(), ok);
        assert_eq!(output.exists(), ok);
    }
}

#[test]
fn an_upgrade_prepares_before_holding_and_never_clears_an_operator_hold() {
    let upgrade = INSTALL
        .split_once("upgrade_node() (")
        .unwrap()
        .1
        .split_once("\n)\n")
        .unwrap()
        .0;
    // upgrade_node must use the target release's multiplet-node (never $ROOT/app)
    // and atomically acquire the hold with `hold acquire`.
    assert!(!upgrade.contains("$ROOT/app/bin/multiplet-node"));
    assert!(upgrade.contains("$ROOT/releases/$target/bin/multiplet-node"));
    assert!(upgrade.contains("hold acquire"));
    assert!(!upgrade.contains("hold on"));
    assert!(!upgrade.contains("hold status"));

    let script = r#"
set -euo pipefail
ROOT=$CASE
CONTROL_ROOT=$CASE/control
SERVICE_USER=test
note() { :; }
fail() { exit 1; }
node_failed() { exit 1; }
node_deploy() {
    echo "$* held=$(cat "$CASE/held")" >> "$CASE/trace"
    if test "$1" = --prepare; then
        test "$MODE" != prepare-fail || return 1
        jq -nc --arg name "$PREPARED" '{prepared:$name}'
    else
        # Simulate an operator issuing `hold on` while switch is running!
        if test "$MODE" = operator-hold-during-switch; then
            seq=$(($(cat "$CASE/seq") + 1))
            echo "$seq" > "$CASE/seq"
            echo true > "$CASE/held"
        fi
        test "$MODE" != switch-fail
    fi
}
sudo() {
    # Verify every node CLI call in upgrade_node uses the target release's binary
    # (never $ROOT/app, which on first cutover or after rollback is the prior release).
    local bin="$3"
    test "$bin" = "$ROOT/releases/$PREPARED/bin/multiplet-node" || {
        echo "wrong binary: $bin" >&2
        return 1
    }
    echo "$bin ${*:6}" >> "$CASE/bin-trace"
    shift 5
    case "$1" in
        config) test "$2 $3" = "import --if-needed" && test ! -e "$CASE/seq-at-import" && cat "$CASE/seq" > "$CASE/seq-at-import";;
        overview) jq -nc --argjson held "$(cat "$CASE/held")" '{held:$held, fleets: [{phase:"running",name:"active"}]}';;
        hold)
            case "$2" in
                acquire)
                    if test "$(cat "$CASE/held")" = true; then
                        jq -nc '{acquired:false, held:true}'
                    else
                        seq=$(($(cat "$CASE/seq") + 1))
                        echo "$seq" > "$CASE/seq"
                        echo true > "$CASE/held"
                        jq -nc --arg tok "1:$seq" '{acquired:true, held:true, token:$tok}'
                    fi
                    ;;
                release-if)
                    if test "$3" = "1:$(cat "$CASE/seq")"; then
                        echo false > "$CASE/held"
                    fi
                    ;;
                *) return 1;;
            esac
            ;;
        *) return 1;;
    esac
}
"#;
    for (mode, initial_held, succeeds, final_held) in [
        ("ok", "false", true, "false"),
        ("ok", "true", true, "true"),
        ("prepare-fail", "false", false, "false"),
        ("switch-fail", "false", false, "false"),
        ("switch-fail", "true", false, "true"),
        ("operator-hold-during-switch", "false", true, "true"),
    ] {
        let name = if initial_held == "true" {
            format!("c0ffee1.{}", "7".repeat(64))
        } else {
            "c0ffee1".to_owned()
        };
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("held"), initial_held).unwrap();
        fs::write(dir.path().join("seq"), "0").unwrap();
        let body = format!("{script}\nupgrade_node() ({upgrade}\n)\nupgrade_node");
        let output = Command::new("bash")
            .arg("-c")
            .arg(&body)
            .env("CASE", dir.path())
            .env("NODE_INSTALL_LOG", dir.path().join("trace"))
            .env("MODE", mode)
            .env("PREPARED", &name)
            .output()
            .unwrap();
        assert_eq!(
            output.status.success(),
            succeeds,
            "mode={mode} initial_held={initial_held}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        let trace = fs::read_to_string(dir.path().join("trace")).unwrap();
        let first = format!("--prepare held={initial_held}\n");
        let expected = if mode == "prepare-fail" {
            first
        } else {
            format!("{first}--live --to {name} held=true\n")
        };
        assert_eq!(trace, expected);
        assert_eq!(
            fs::read_to_string(dir.path().join("held")).unwrap().trim(),
            final_held,
            "mode={mode} initial_held={initial_held}"
        );
        // On switch-fail when unheld, verify EXIT trap called hold release-if with target binary.
        if mode == "switch-fail" && initial_held == "false" {
            let bin_trace = fs::read_to_string(dir.path().join("bin-trace")).unwrap();
            assert!(bin_trace.contains(&format!(
                "{}/releases/{name}/bin/multiplet-node hold release-if 1:1",
                dir.path().display()
            )));
        }
        // The config store is imported (store wins) before the hold and before anything opens the node.
        if mode != "prepare-fail" {
            let bin_trace = fs::read_to_string(dir.path().join("bin-trace")).unwrap();
            assert!(bin_trace.lines().next().unwrap().ends_with("config import --if-needed"), "{bin_trace}");
            assert_eq!(fs::read_to_string(dir.path().join("seq-at-import")).unwrap().trim(), "0");
        }
        // When already held, release-if must never be called at all.
        if initial_held == "true" && mode != "prepare-fail" {
            let bin_trace = fs::read_to_string(dir.path().join("bin-trace")).unwrap();
            assert!(!bin_trace.contains("release-if"));
        }
    }
}

#[test]
fn installer_uses_mktemp_logs_shell_quoted_launcher_and_https_fetch() {
    assert!(!INSTALL.contains("/tmp/multiplet-golden.log"));
    assert!(!INSTALL.contains("/tmp/multiplet-node-install.log"));
    assert!(INSTALL.contains("mktemp /tmp/multiplet-golden.XXXXXX.log"));
    assert!(INSTALL.contains("mktemp /tmp/multiplet-node-install.XXXXXX.log"));
    assert!(INSTALL.contains("printf '%q' \"$CONTROL_ROOT\""));
    assert!(INSTALL.contains("printf '%q' \"$ROOT/app/bin/multiplet-node\""));
    assert!(INSTALL.contains("printf '%q' \"$ROOT/app/bin/multiplet\""));

    let fetch = include_str!("../../../images/fetch.sh");
    for line in fetch.lines().filter(|l| l.trim_start().starts_with("curl ")) {
        assert!(
            line.contains("--proto '=https'") && line.contains("--tlsv1.2"),
            "curl in images/fetch.sh must pin HTTPS + TLS 1.2: {line}"
        );
    }
}
