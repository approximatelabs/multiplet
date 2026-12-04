use super::*;
use clap::error::ErrorKind;

#[test]
fn later_targets_replace_earlier_ones() {
    let cli = Cli::parse(&[
        "message",
        "fleet name",
        "two words",
        "--to",
        "a",
        "b",
        "--to",
        "c",
    ])
    .unwrap();
    let Command::Api(ApiCommand::Message { target, text, to }) = cli.command else {
        panic!("expected a message");
    };
    assert_eq!(target.fleet, "fleet name");
    assert_eq!(text, "two words");
    assert_eq!(to, ["c"]);
}

#[test]
fn file_arguments_keep_unix_path_bytes() {
    use std::os::unix::ffi::OsStrExt;
    let path = OsStr::from_bytes(b"fleet-\xff.yaml");
    let cli = Cli::parse(&[OsStr::new("validate"), path, OsStr::new("--local")]).unwrap();
    let Command::Validate {
        file, local: true, ..
    } = cli.command
    else {
        panic!("expected local validation");
    };
    assert_eq!(file.as_os_str(), path);

    let cli = Cli::parse(&["download", "fleet", "--out", ""]).unwrap();
    let Command::Api(ApiCommand::Download { out: Some(out), .. }) = cli.command else {
        panic!("expected a download with a destination argument");
    };
    assert!(out.as_os_str().is_empty());
}

#[test]
fn delegated_commands_keep_their_full_argument_tail() {
    for (group, tail) in [
        ("node", vec!["--state", "node/state", "overview"]),
        ("config", vec!["--state", "node/state", "list"]),
        ("archive", vec!["ls", "run", "--json"]),
        ("view", vec!["--live", "run", "--port", "8300"]),
        ("view", vec!["--endpoint", "value", "--token-file=opaque"]),
        ("view", vec!["--token-file"]),
    ] {
        let mut argv = vec!["--endpoint", "control", "--token-file=ignored", group];
        argv.extend(&tail);
        let cli = Cli::parse(&argv).unwrap();
        let forwarded = match cli.command {
            Command::Node(args)
            | Command::Config(args)
            | Command::Archive(args)
            | Command::View(args) => args,
            _ => panic!("expected a delegated command: {argv:?}"),
        };
        assert_eq!(forwarded.args, tail);
    }
}

#[test]
fn parsing_errors_keep_usage_status() {
    for (argv, kind) in [
        (
            &["model", "set", "name", "--url", "url"][..],
            ErrorKind::MissingRequiredArgument,
        ),
        (
            &["list", "--state", "starting"][..],
            ErrorKind::InvalidValue,
        ),
        (&["extend", "fleet", "oops"][..], ErrorKind::ValueValidation),
        (
            &["message", "fleet", "text", "--to"][..],
            ErrorKind::InvalidValue,
        ),
        (&["logout", "--bogus"][..], ErrorKind::UnknownArgument),
        (
            &["stop", "fleet", "--mode", "fast"][..],
            ErrorKind::UnknownArgument,
        ),
    ] {
        let Err(err) = Cli::parse(argv) else {
            panic!("unexpected parse success: {argv:?}");
        };
        assert_eq!(err.kind(), kind, "{argv:?}");
        assert_eq!(err.exit_code(), 2, "{argv:?}");
        assert!(err.use_stderr());
    }
}
