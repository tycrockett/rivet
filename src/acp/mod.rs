//! Minimal ACP (Agent Client Protocol) v1 stdio JSON-RPC 2.0 client, plus
//! native support for `rho --mode rpc` (JSON-lines RPC daemon) and Claude Code's
//! bidirectional `stream-json` SDK protocol.
//!
//! Spawns any ACP-speaking binary (`omp acp`, `goose acp`, …), `rho --mode rpc`,
//! or `claude` in a workspace directory, completes the session handshake, and
//! streams assistant/tool/permission events back over an unbounded channel.

use std::{
    collections::{BTreeMap, HashMap, HashSet, VecDeque},
    ffi::OsString,
    io::{BufRead, BufReader, Read, Write},
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    sync::{
        Arc, Mutex, OnceLock,
        atomic::{AtomicBool, AtomicU64, Ordering},
        mpsc as std_mpsc,
    },
    thread,
    time::{Duration, Instant, SystemTime},
};

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::sync::mpsc::{Receiver, Sender, channel};

/// Bounded channel capacity between an agent subprocess reader and its consumer
/// (`acpd` or direct UI), applying natural OS stdout pipe backpressure under load.
pub(crate) const EVENT_CHANNEL_CAPACITY: usize = 1024;

/// Bounded event receiver returned by [`AcpClient::spawn*`] and [`AcpClient::attach_daemon`].
pub type EventReceiver = Receiver<AcpEvent>;

/// Bounded event sender wrapper: `.send()` blocks on backpressure (used by
/// subprocess reader threads) while `.try_send()` is non-blocking (used by
/// stderr watchers and multiplexed socket dispatchers).
#[derive(Clone)]
pub(crate) struct EventSender(Sender<AcpEvent>);

impl EventSender {
    pub(crate) fn new(tx: Sender<AcpEvent>) -> Self {
        Self(tx)
    }

    pub(crate) fn send(&self, event: AcpEvent) -> Result<(), tokio::sync::mpsc::error::SendError<AcpEvent>> {
        self.0.blocking_send(event)
    }

    pub(crate) fn try_send(&self, event: AcpEvent) -> Result<(), tokio::sync::mpsc::error::TrySendError<AcpEvent>> {
        self.0.try_send(event)
    }
}

pub(crate) fn event_channel() -> (EventSender, EventReceiver) {
    let (tx, rx) = channel(EVENT_CHANNEL_CAPACITY);
    (EventSender::new(tx), rx)
}

use crate::{settings::Settings, state::Shell};

pub const ACP_COMMAND_KEY: &str = "acpCommand";
pub const ACP_ARGS_KEY: &str = "acpArgs";
pub const ACP_MODES_KEY: &str = "acpModes";
pub const DEFAULT_ACP_COMMAND: &str = "omp acp";

const PROTOCOL_VERSION: u64 = 1;
const STDERR_TAIL_LINES: usize = 20;


mod adapter;
mod client;
mod discovery;
mod host_caps;
mod pr_detect;
mod protocol;
mod settings;
mod transport;
mod types;
mod usage;
#[cfg(test)]
mod tests;

use self::adapter::*;
use self::discovery::*;
#[cfg(test)]
use self::pr_detect::*;
#[cfg(test)]
use self::protocol::acp::*;
use self::protocol::claude::*;
#[cfg(test)]
use self::protocol::rho::*;
use self::settings::*;
use self::transport::*;
use self::usage::*;

pub use self::client::AcpClient;
pub(crate) use self::discovery::{is_claude_harness, spawn_acp_probe};
pub(crate) use self::pr_detect::{contains_github_pr_url, tool_indicates_pr_change, tool_raw_input_cwd};
pub use self::settings::{
    default_args_of, default_command_setting, default_mode_for, default_modes_of, harness_key,
    parse_command_with_settings, set_default_args, set_default_command, set_default_mode, split_shell_words,
};
pub(crate) use self::types::{MAX_TOOL_OUTPUT_BYTES, cap_tool_output};
pub use self::types::{
    AcpEvent, BackgroundJobUpdate, CommandSpec, ContextUsage, ElicitationField, ElicitationFieldKind,
    ElicitationOption, ElicitationRequest, HarnessCapabilities, McpServerConfig, PermissionDiff, PermissionOption,
    PermissionRequest, PlanEntry, PromptBlock, QueueForceMode, SessionConfigChoice, SessionConfigOption, SessionMode,
    SessionModel, SessionModels, SessionModes, SessionStartMode, SlashCommand, ToolCallData, ToolCallPatch, ToolDiff,
    ToolLocation, ToolStatus, TurnUsage,
};
use self::types::{PendingMethod, extract_input_diffs_and_locations};
