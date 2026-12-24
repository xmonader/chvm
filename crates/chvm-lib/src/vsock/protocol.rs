use serde::Serialize;

/// Vsock port for exec command requests.
pub const VSOCK_PORT_EXEC: u32 = 1024;

/// CID that accepts connections from any source.
pub const VSOCK_CID_ANY: u32 = 0xFFFFFFFF;

/// Opens a session: runs a command in the guest or, with `input`, provides the
/// input of the workload.
///
/// NOTE: Keep in sync with Request in chvm-init/src/exec_handler.rs
/// (chvm-init is a separate guest binary and can't depend on chvm-lib).
#[derive(Debug, Default, Serialize)]
pub struct SessionRequest {
    pub input: bool,
    /// Run an interactive shell instead of `cmd`.
    pub shell: bool,
    pub cmd: Vec<String>,
    pub env: Vec<String>,
    pub working_dir: Option<String>,
    /// The client will send input for the command.
    pub stdin: bool,
    /// Run the command on a terminal with this many rows and columns, zeros if
    /// unknown.
    pub tty: Option<(u16, u16)>,
}

/// Asks the guest to shut down, sent on [`VSOCK_PORT_EXEC`] in place of an
/// [`SessionRequest`]. The guest answers with a [`FRAME_SHUTDOWN_ACK`] frame.
/// NOTE: Keep in sync with Request in chvm-init/src/exec_handler.rs
#[derive(Debug, Serialize)]
pub struct ShutdownRequest {
    pub shutdown: bool,
    /// Time for all of it: ending the processes, syncing and powering off.
    pub grace_ms: u64,
}

/// Asks which IPv4 address the guest has on its network interface, sent like a
/// [`ShutdownRequest`]. The guest answers with it, or with nothing, as the
/// output of a command.
/// NOTE: Keep in sync with Request in chvm-init/src/exec_handler.rs
#[derive(Debug, Serialize)]
pub struct AddressRequest {
    pub address: bool,
}

/// Framing of everything that follows the request, in both directions:
/// `[1 byte type][4 bytes big-endian u32 length][payload]`. Data is relayed
/// verbatim.
///
/// NOTE: Keep these constants in sync with chvm-init/src/exec_handler.rs
/// (chvm-init is a separate guest binary and can't depend on chvm-lib).
pub const FRAME_STDOUT: u8 = 1;
pub const FRAME_STDERR: u8 = 2;
/// Terminal frame; payload is a 4-byte big-endian i32 exit code.
pub const FRAME_EXIT: u8 = 3;
/// Out-of-band error (e.g. failed to spawn); payload is a UTF-8 message.
pub const FRAME_ERROR: u8 = 4;
/// The guest has started to shut down; empty payload, no further frames.
pub const FRAME_SHUTDOWN_ACK: u8 = 5;
pub const FRAME_HEADER_LEN: usize = 5;
/// Largest single-frame payload the host will accept, to bound allocation.
pub const MAX_FRAME_PAYLOAD: usize = 16 * 1024 * 1024;

/// Host to guest: input. An empty one means the end of it.
pub const FRAME_STDIN: u8 = 16;
/// Host to guest: rows and columns of the terminal, each a big-endian u16.
pub const FRAME_RESIZE: u8 = 17;

pub fn encode_frame(kind: u8, payload: &[u8]) -> Vec<u8> {
    let mut frame = Vec::with_capacity(FRAME_HEADER_LEN + payload.len());
    frame.push(kind);
    frame.extend_from_slice(&(payload.len() as u32).to_be_bytes());
    frame.extend_from_slice(payload);
    frame
}

pub fn encode_resize(rows: u16, cols: u16) -> Vec<u8> {
    encode_frame(
        FRAME_RESIZE,
        &[rows.to_be_bytes(), cols.to_be_bytes()].concat(),
    )
}
