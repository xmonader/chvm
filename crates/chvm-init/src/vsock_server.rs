// NOTE: Keep in sync with chvm-lib/src/vsock/protocol.rs
// (chvm-init is a separate guest binary and can't depend on chvm-lib).
use std::os::fd::{FromRawFd, OwnedFd};
use std::sync::atomic::{AtomicUsize, Ordering};

const VSOCK_PORT_EXEC: u32 = 1024;
const VSOCK_PORT_SHELL: u32 = 1025;
const VSOCK_CID_ANY: u32 = 0xFFFFFFFF;

/// Cap on concurrent handler threads so a connection flood can't exhaust guest
/// memory by spawning unbounded threads. Shared across the exec/shell servers.
const MAX_ACTIVE_HANDLERS: usize = 64;
/// Extra handlers that may only turn the client away with an error, or accept
/// a shutdown request.
const RESERVED_HANDLERS: usize = 8;
static ACTIVE_HANDLERS: AtomicUsize = AtomicUsize::new(0);

/// A claim on one handler slot, released on drop so that neither a panic nor
/// a failure to start the handler can leak it.
struct Slot {
    overloaded: bool,
}

impl Slot {
    fn claim() -> Option<Self> {
        let before = ACTIVE_HANDLERS.fetch_add(1, Ordering::AcqRel);
        if before >= MAX_ACTIVE_HANDLERS + RESERVED_HANDLERS {
            ACTIVE_HANDLERS.fetch_sub(1, Ordering::AcqRel);
            return None;
        }
        Some(Self {
            overloaded: before >= MAX_ACTIVE_HANDLERS,
        })
    }
}

impl Drop for Slot {
    fn drop(&mut self) {
        ACTIVE_HANDLERS.fetch_sub(1, Ordering::AcqRel);
    }
}

/// A connection handler; the flag says the server is over its session limit.
type Handler = fn(OwnedFd, bool);

/// Whether a connection comes from the host. The servers hand out root, and
/// with vsock loopback any process in the guest can connect to them too.
fn is_host(peer: &libc::sockaddr_vm) -> bool {
    peer.svm_family == libc::AF_VSOCK as libc::sa_family_t && peer.svm_cid == libc::VMADDR_CID_HOST
}

/// Run a vsock server on the given port, dispatching connections to handler.
fn run_server(port: u32, name: &str, handler: Handler) {
    let fd = match create_vsock_listener(port) {
        Ok(fd) => fd,
        Err(e) => {
            eprintln!("[init] Warning: Failed to create {name} vsock: {e}");
            return;
        }
    };

    println!("[init] {name} server listening on vsock port {port}");

    loop {
        let mut peer: libc::sockaddr_vm = unsafe { std::mem::zeroed() };
        let mut peer_len = std::mem::size_of_val(&peer) as libc::socklen_t;
        let conn_fd = unsafe {
            libc::accept4(
                fd,
                (&raw mut peer).cast(),
                &mut peer_len,
                libc::SOCK_CLOEXEC,
            )
        };
        if conn_fd < 0 {
            // Back off on error (e.g. EMFILE under fd exhaustion) instead of
            // busy-spinning and pegging a CPU.
            std::thread::sleep(std::time::Duration::from_millis(50));
            continue;
        }
        let conn = unsafe { OwnedFd::from_raw_fd(conn_fd) };
        if !is_host(&peer) {
            eprintln!(
                "[init] {name}: rejected connection from CID {}",
                peer.svm_cid
            );
            continue;
        }
        let Some(slot) = Slot::claim() else {
            eprintln!("[init] {name}: handler limit reached, dropping connection");
            continue;
        };
        // On failure the closure is dropped, closing the connection and
        // releasing the slot.
        let started = std::thread::Builder::new().spawn(move || {
            handler(conn, slot.overloaded);
            drop(slot);
        });
        if let Err(e) = started {
            eprintln!("[init] {name}: cannot start a handler: {e}");
        }
    }
}

pub fn run_exec_server() {
    run_server(VSOCK_PORT_EXEC, "Exec", crate::exec_handler::handle_exec);
}

pub fn run_shell_server() {
    run_server(
        VSOCK_PORT_SHELL,
        "Shell",
        crate::shell_handler::handle_shell,
    );
}

fn create_vsock_listener(port: u32) -> Result<i32, String> {
    unsafe {
        let fd = libc::socket(libc::AF_VSOCK, libc::SOCK_STREAM | libc::SOCK_CLOEXEC, 0);
        if fd < 0 {
            return Err(format!(
                "socket() failed: {}",
                std::io::Error::last_os_error()
            ));
        }

        // Build sockaddr_vm
        let mut addr: libc::sockaddr_vm = std::mem::zeroed();
        addr.svm_family = libc::AF_VSOCK as u16;
        addr.svm_cid = VSOCK_CID_ANY;
        addr.svm_port = port;

        let addr_ptr = &addr as *const libc::sockaddr_vm as *const libc::sockaddr;
        let addr_len = std::mem::size_of::<libc::sockaddr_vm>() as libc::socklen_t;

        if libc::bind(fd, addr_ptr, addr_len) < 0 {
            libc::close(fd);
            return Err(format!(
                "bind() failed: {}",
                std::io::Error::last_os_error()
            ));
        }

        if libc::listen(fd, 32) < 0 {
            libc::close(fd);
            return Err(format!(
                "listen() failed: {}",
                std::io::Error::last_os_error()
            ));
        }

        Ok(fd)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_the_host_may_connect() {
        let mut peer: libc::sockaddr_vm = unsafe { std::mem::zeroed() };
        assert!(!is_host(&peer), "unset address");
        peer.svm_family = libc::AF_VSOCK as libc::sa_family_t;
        for (cid, allowed) in [
            (2, true),
            (0, false),
            (1, false),
            (3, false),
            (u32::MAX, false),
        ] {
            peer.svm_cid = cid;
            assert_eq!(is_host(&peer), allowed, "CID {cid}");
        }
    }

    #[test]
    fn slots_are_released_on_panic_and_bounded() {
        let result = std::thread::spawn(|| {
            let _slot = Slot::claim().unwrap();
            panic!("handler bug");
        })
        .join();
        assert!(result.is_err());
        assert_eq!(ACTIVE_HANDLERS.load(Ordering::Acquire), 0);

        let slots: Vec<_> = std::iter::from_fn(Slot::claim).collect();
        assert_eq!(slots.len(), MAX_ACTIVE_HANDLERS + RESERVED_HANDLERS);
        assert!(!slots[MAX_ACTIVE_HANDLERS - 1].overloaded);
        assert!(slots[MAX_ACTIVE_HANDLERS].overloaded);
        drop(slots);
        assert_eq!(ACTIVE_HANDLERS.load(Ordering::Acquire), 0);
    }
}
