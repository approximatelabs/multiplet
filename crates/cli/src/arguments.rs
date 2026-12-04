use clap::{
    builder::{OsStringValueParser, TypedValueParser},
    Args, Parser, Subcommand,
};
use std::{
    ffi::{OsStr, OsString},
    path::PathBuf,
};

/// Signed decimal integers on the command line allow underscores after the first digit.
fn integer(text: &str) -> Result<i128, std::num::ParseIntError> {
    if text.contains('_') && text.trim_start_matches(['+', '-']).starts_with(|c: char| c.is_ascii_digit()) {
        text.replace('_', "").parse()
    } else {
        text.parse()
    }
}

fn workers(text: &str) -> Result<usize, std::num::ParseIntError> {
    Ok(usize::try_from(integer(text)?.max(0)).unwrap_or(usize::MAX))
}

fn path_parser() -> impl TypedValueParser<Value = PathBuf> {
    // An empty argument still reaches the handler, which may use a default.
    OsStringValueParser::new().map(PathBuf::from)
}

#[derive(Parser)]
#[command(
    name = "multiplet",
    about = "Run fleets of AI agents on your own control plane or on multiplet.ai.",
    disable_help_subcommand = true,
    args_override_self = true,
    infer_long_args = true
)]
pub(crate) struct Cli {
    #[command(flatten)]
    pub(crate) connection: Connection,
    #[command(subcommand)]
    pub(crate) command: Command,
}

#[derive(Args)]
pub(crate) struct Connection {
    /// Control plane or hosted API URL (fallback: MULTIPLET_ENDPOINT).
    #[arg(long, global = true)]
    pub(crate) endpoint: Option<String>,
    /// File holding the admin token or API key (fallback: MULTIPLET_TOKEN_FILE).
    #[arg(long, global = true)]
    pub(crate) token_file: Option<String>,
}

#[derive(Args)]
pub(crate) struct Mutation {
    /// Confirm an operation that can spend credits or change a fleet.
    #[arg(long)]
    pub(crate) yes: bool,
    /// Print the request without sending it.
    #[arg(long)]
    pub(crate) dry_run: bool,
    /// Request UUID. Retrying with the same ID applies it once.
    #[arg(long)]
    pub(crate) request_id: Option<String>,
}

#[derive(Args)]
pub(crate) struct FleetMutation {
    /// Fleet ID or display name.
    pub(crate) fleet: String,
    #[command(flatten)]
    pub(crate) mutation: Mutation,
}

#[derive(Args)]
pub(crate) struct Forwarded {
    #[arg(
        value_name = "ARGS",
        allow_hyphen_values = true,
        trailing_var_arg = true
    )]
    pub(crate) args: Vec<OsString>,
}

#[derive(Subcommand)]
pub(crate) enum Command {
    /// Store an endpoint and token for later commands.
    Login {
        /// This machine's node (http://127.0.0.1:8118), a control plane, or the hosted API (https://api.multiplet.ai).
        url: String,
        /// Store credentials without checking them against the endpoint.
        #[arg(long)]
        no_verify: bool,
    },
    /// Forget the stored token.
    Logout,
    /// Check a fleet file locally and with the endpoint without spending credits.
    Validate {
        /// Print the request and send nothing.
        #[arg(long)]
        dry_run: bool,
        #[arg(value_parser = path_parser())]
        file: PathBuf,
        /// Only run local checks.
        #[arg(long)]
        local: bool,
    },
    /// Launch a fleet from a fleet file.
    Run {
        #[command(flatten)]
        mutation: Mutation,
        #[arg(value_parser = path_parser())]
        file: PathBuf,
        /// Display name (default: metadata.name).
        #[arg(long)]
        name: Option<String>,
        /// Queue priority, higher first (default: the file's spec.priority, 0).
        #[arg(long, allow_negative_numbers = true, value_parser = integer)]
        priority: Option<i128>,
        /// Follow the fleet after launch.
        #[arg(long)]
        watch: bool,
        #[arg(long, allow_negative_numbers = true, default_value = "5", hide = true)]
        interval: f64,
    },
    /// Prebuild an image from a setup script.
    Build {
        #[command(flatten)]
        mutation: Mutation,
        #[arg(long, value_parser = path_parser())]
        setup: PathBuf,
        /// Seed a build volume with a directory (repeatable, default volume: shared).
        #[arg(long, value_name = "[VOLUME=]DIR")]
        seed: Vec<OsString>,
        #[arg(long, default_value = "golden")]
        base: String,
    },
    #[command(flatten)]
    Api(ApiCommand),
    /// List or change the local node's configuration.
    #[command(
        disable_help_flag = true,
        after_help = "To inspect the configuration, run `multiplet config --state STATE list`."
    )]
    Config(Forwarded),
    /// Operate a node through the installed multiplet-node binary.
    #[command(
        disable_help_flag = true,
        after_help = "For a local overview, run `multiplet node --state STATE overview`."
    )]
    Node(Forwarded),
    /// Pack, list, search, read, diff and extract run archives.
    #[command(disable_help_flag = true)]
    Archive(Forwarded),
    /// Explore an archived or live run in the browser.
    #[command(disable_help_flag = true)]
    View(Forwarded),
}

#[derive(Subcommand)]
pub(crate) enum ApiCommand {
    /// List waiting fleets in start order, with their reasons.
    Queue,
    /// List fleets.
    List {
        /// Only the fleet with this display name.
        #[arg(long)]
        name: Option<String>,
        /// Filter by fleet state.
        #[arg(long, value_parser = ["running", "stopped", "deleting"])]
        state: Option<String>,
    },
    /// Show a fleet by ID or display name.
    Status {
        /// Fleet ID or display name.
        fleet: String,
        /// The cached live summary with per-agent states.
        #[arg(long)]
        live: bool,
    },
    /// Follow a fleet to its stop. Exit 1 if it failed.
    Watch {
        /// Fleet ID or display name.
        fleet: String,
        /// Seconds between polls.
        #[arg(long, allow_negative_numbers = true, default_value = "5")]
        interval: f64,
    },
    /// Send a message to a fleet's agents.
    Message {
        #[command(flatten)]
        target: FleetMutation,
        text: String,
        /// Only these agents (default: every agent).
        #[arg(long, value_name = "AGENT", num_args = 1.., action = clap::ArgAction::Set)]
        to: Vec<String>,
    },
    /// Send a message and print replies as they arrive, then show who has yet to reply.
    Ask {
        #[command(flatten)]
        target: FleetMutation,
        text: String,
        /// Only these agents (default: every agent).
        #[arg(long, value_name = "AGENT", num_args = 1.., action = clap::ArgAction::Set)]
        to: Vec<String>,
        /// Seconds to collect replies. Use 0 to send without waiting.
        #[arg(long, allow_negative_numbers = true, default_value = "300")]
        timeout: f64,
    },
    /// Print what a fleet's agents publish as JSON lines.
    Outbox {
        /// Fleet ID or display name.
        fleet: String,
        /// Only entries after this sequence number.
        #[arg(long, allow_negative_numbers = true, default_value = "0", value_parser = integer)]
        after: i128,
        /// Only entries by these agents.
        #[arg(long, value_name = "AGENT", num_args = 1.., action = clap::ArgAction::Set)]
        agent: Vec<String>,
        /// Only entries of these kinds (result, source, request, ...).
        #[arg(long, value_name = "KIND", num_args = 1.., action = clap::ArgAction::Set)]
        kind: Vec<String>,
        /// Only replies to this request.
        #[arg(long, value_name = "REQUEST_ID")]
        reply_to: Option<String>,
        /// Keep printing new entries (long poll; Ctrl-C stops).
        #[arg(long)]
        follow: bool,
    },
    /// Show who has answered a request and who has yet to reply.
    Replies {
        /// Fleet ID or display name.
        fleet: String,
        request_id: String,
        /// Print replies as they arrive until all have answered.
        #[arg(long)]
        follow: bool,
        /// Seconds to wait when following replies.
        #[arg(long, allow_negative_numbers = true, default_value = "300")]
        timeout: f64,
    },
    /// Permanently delete a stopped fleet and its saved runs.
    Delete {
        /// Fleet ID or display name.
        fleet: String,
        /// Confirm permanent deletion.
        #[arg(long)]
        yes: bool,
        /// Request a deletion inventory without removing anything.
        #[arg(long)]
        dry_run: bool,
    },
    /// Stop a fleet and save its run.
    Stop(FleetMutation),
    /// Continue a stopped fleet whose run is still on its node.
    Resume(FleetMutation),
    /// Set a queued fleet's priority. Higher priorities start first.
    Prioritize {
        #[command(flatten)]
        target: FleetMutation,
        #[arg(allow_negative_numbers = true, value_parser = integer)]
        priority: i128,
    },
    /// Print a fleet's event log as JSON lines.
    Logs {
        /// Fleet ID or display name.
        fleet: String,
        /// Only events after this sequence number.
        #[arg(long, allow_negative_numbers = true, value_parser = integer)]
        after: Option<i128>,
        /// Keep printing new events (Ctrl-C stops).
        #[arg(long)]
        follow: bool,
        /// Seconds between polls.
        #[arg(long, allow_negative_numbers = true, default_value = "5")]
        interval: f64,
    },
    /// Add running time to a fleet.
    Extend {
        #[command(flatten)]
        target: FleetMutation,
        #[arg(allow_negative_numbers = true, value_parser = integer)]
        seconds: i128,
    },
    /// List a directory in one of a fleet's writable volumes.
    Files {
        /// Fleet ID or display name.
        fleet: String,
        #[arg(default_value = "/")]
        path: String,
        /// Writable volume name (default: the fleet's default volume).
        #[arg(long, value_name = "NAME")]
        volume: Option<String>,
    },
    /// Download a file or directory from a fleet's writable volume.
    Pull {
        /// Fleet ID or display name.
        fleet: String,
        path: String,
        /// Writable volume name (default: the fleet's default volume).
        #[arg(long, value_name = "NAME")]
        volume: Option<String>,
        /// Destination (default: the path's last name here; - for stdout).
        #[arg(long, short = 'o', value_parser = path_parser())]
        out: Option<PathBuf>,
    },
    /// Download a fleet's writable volume or a path within it.
    Download {
        /// Fleet ID or display name.
        fleet: String,
        /// A path in the volume (default: all of it).
        path: Option<String>,
        /// Writable volume name (default: the fleet's default volume).
        #[arg(long, value_name = "NAME")]
        volume: Option<String>,
        /// One tar file instead (the single-bundle download).
        #[arg(long)]
        tar: bool,
        /// Destination directory (or tar file with --tar).
        #[arg(long, short = 'o', value_parser = path_parser())]
        out: Option<PathBuf>,
        /// Blobs downloaded at once (default: 8).
        #[arg(long, allow_negative_numbers = true, default_value = "8", value_parser = workers)]
        parallel: usize,
    },
    /// Show a prebuilt image by tag.
    Image { tag: String },
    /// Show a fleet's image build logs.
    BuildLog {
        /// Fleet ID or display name.
        fleet: String,
        /// Read only this image from the fleet file.
        #[arg(long)]
        image: Option<String>,
        /// Maximum bytes to read from each log.
        #[arg(long, allow_negative_numbers = true, value_parser = integer)]
        tail_bytes: Option<i128>,
    },
    /// Manage versioned datasets.
    Dataset {
        #[command(subcommand)]
        action: DatasetCommand,
    },
    /// Manage named model endpoints.
    Model {
        #[command(subcommand)]
        action: ModelCommand,
    },
    /// Manage secrets referenced by fleet files and model endpoints.
    Secret {
        #[command(subcommand)]
        action: SecretCommand,
    },
    /// Show the endpoint's limits, sizes, models and apps.
    Limits,
    /// Show each node's resource budget, held and free capacity.
    Capacity,
    /// Show account and credit information on the hosted service.
    Account,
    /// Show usage accounting for a fleet or agent.
    Usage {
        /// Fleet ID or display name. Omit to show usage across fleets.
        fleet: Option<String>,
        /// Filter to one agent.
        #[arg(long)]
        agent: Option<String>,
        /// Maximum number of records to return.
        #[arg(long, allow_negative_numbers = true, value_parser = integer)]
        limit: Option<i128>,
        /// Pagination cursor from the previous result.
        #[arg(long)]
        cursor: Option<String>,
    },
}

#[derive(Subcommand)]
pub(crate) enum DatasetCommand {
    /// Upload a directory as a dataset version.
    Push {
        #[arg(value_parser = path_parser())]
        directory: PathBuf,
        /// The dataset (created if new).
        #[arg(long)]
        name: String,
        /// Also point this tag at the version (latest always moves to it).
        #[arg(long)]
        tag: Option<String>,
        /// Parts uploaded at once.
        #[arg(long, allow_negative_numbers = true, default_value = "8", value_parser = workers)]
        parallel: usize,
    },
    /// Download a dataset version into a directory.
    Pull {
        /// A dataset, with a tag or a 64-hex digest (default @latest).
        #[arg(value_name = "NAME[@REF]")]
        r#ref: String,
        #[arg(value_parser = path_parser())]
        directory: PathBuf,
        /// Blobs downloaded at once.
        #[arg(long, allow_negative_numbers = true, default_value = "8", value_parser = workers)]
        parallel: usize,
    },
    /// Register a fleet volume or saved run as a dataset version on the endpoint.
    FromFleet {
        /// Fleet ID or display name.
        fleet: String,
        /// Writable volume name (default: the fleet's default volume).
        #[arg(long, value_name = "NAME")]
        volume: Option<String>,
        /// Only this directory (or file) inside the volume.
        #[arg(long)]
        path: Option<String>,
        /// Register the whole saved run from stop N.
        #[arg(long, value_name = "N", allow_negative_numbers = true, value_parser = integer)]
        run: Option<i128>,
        /// The dataset (default: fleet-<id>.<volume> or fleet-<id>.run-<n>).
        #[arg(long)]
        name: Option<String>,
        /// Also point this tag at the version (latest always moves to it).
        #[arg(long)]
        tag: Option<String>,
    },
    /// List datasets.
    List,
    /// Show a dataset's versions and tags.
    Show { name: String },
    /// Point a tag at a version.
    Tag {
        name: String,
        tag: String,
        r#ref: String,
    },
    /// Delete a dataset, a version or a tag.
    Rm {
        /// Print the request and send nothing.
        #[arg(long)]
        dry_run: bool,
        /// A dataset, or a version by tag or 64-hex digest.
        #[arg(value_name = "NAME[@REF]")]
        r#ref: String,
        /// Delete the tag REF only; its version stays.
        #[arg(long)]
        tag_only: bool,
        /// Confirm the deletion.
        #[arg(long)]
        yes: bool,
    },
}

#[derive(Subcommand)]
pub(crate) enum ModelCommand {
    /// Register or replace a named model endpoint.
    Set {
        name: String,
        /// The server's API base, e.g. https://host/v1 (optional for --mode responses or anthropic).
        #[arg(long)]
        url: Option<String>,
        /// The server's model id (its /v1/models id).
        #[arg(long)]
        model: String,
        /// Hosted wire protocol: openai-chat (default), responses (OpenAI Responses), or anthropic (Anthropic Messages).
        #[arg(long)]
        mode: Option<String>,
        /// The name of the secret holding its API key (multiplet secret set).
        #[arg(long, value_name = "SECRET")]
        key: Option<String>,
        /// The context window (default: read from the server).
        #[arg(long, allow_negative_numbers = true, value_parser = integer)]
        context: Option<i128>,
        #[arg(long, allow_negative_numbers = true, value_parser = integer)]
        max_new_tokens: Option<i128>,
        /// Concurrent requests.
        #[arg(long, allow_negative_numbers = true, value_parser = integer)]
        admission: Option<i128>,
        /// Chat format (messages, the default).
        #[arg(long)]
        template: Option<String>,
        /// A tokenizer installed on the node (a file name).
        #[arg(long)]
        tokenizer: Option<String>,
        /// JSON request field such as temperature=0.6 (repeatable).
        #[arg(long, value_name = "NAME=VALUE")]
        sampling: Vec<String>,
        /// Provider extension JSON field such as 'reasoning={"effort":"high"}' (repeatable).
        #[arg(long, value_name = "NAME=VALUE")]
        provider_option: Vec<String>,
        /// Extra HTTP request header such as anthropic-beta=value (repeatable).
        #[arg(long, value_name = "NAME=VALUE")]
        header: Vec<String>,
        /// Ask OpenAI Responses for strict tool-schema validation (--mode responses only).
        #[arg(long)]
        strict_tools: Option<bool>,
        /// Prompt cache TTL: 5m or 1h (--mode anthropic only).
        #[arg(long)]
        cache_ttl: Option<String>,
    },
    /// List named models.
    List,
    /// Remove a named model endpoint.
    Rm { name: String },
}

#[derive(Subcommand)]
pub(crate) enum SecretCommand {
    /// Read a secret from a prompt, stdin or a file.
    Set {
        name: String,
        /// Read the value from this file.
        #[arg(long, value_name = "PATH", value_parser = path_parser())]
        from_file: Option<PathBuf>,
    },
    /// List secret names.
    List,
    /// Remove a secret.
    Rm { name: String },
}

impl Cli {
    pub(crate) fn parse(argv: &[impl AsRef<OsStr>]) -> Result<Self, clap::Error> {
        // Operator commands own their entire argument tail, including option
        // names that overlap our global flags and an explicit `--`.
        let mut prefix = argv.iter().map(AsRef::as_ref).enumerate();
        let (split, delimiter) = loop {
            match prefix
                .next()
                .and_then(|(index, arg)| Some((index, arg.to_str()?)))
            {
                Some((index, "config" | "node" | "archive" | "view")) => {
                    break (index + 1, Some(OsStr::new("--")));
                }
                // Root long options each take one value. Clap validates the prefix.
                Some((_, option)) if option.starts_with("--") && option.len() > 2 => {
                    if !option.contains('=') {
                        prefix.next();
                    }
                }
                _ => break (argv.len(), None),
            }
        };
        let (head, tail) = argv.split_at(split);
        Self::try_parse_from(
            std::iter::once(OsStr::new("multiplet"))
                .chain(head.iter().map(AsRef::as_ref))
                .chain(delimiter)
                .chain(tail.iter().map(AsRef::as_ref)),
        )
    }
}

#[cfg(test)]
mod tests;
