mod cmdline_parser;
mod devices;
mod dhcp;
mod disks;
mod exec_handler;
pub(crate) mod helpers;
mod mounts;
mod mycelium;
mod mycelium_link;
mod network;
mod process;
mod pty;
mod root_resize;
mod rootfs;
mod serial_console;
mod signal;
mod user;
mod vsock_server;
mod workload;

fn main() {
    if version_requested() {
        println!("chvm-init {}", env!("CHVM_FULL_VERSION"));
        return;
    }

    // Shutting down signals every process there is, which must never happen on
    // a host where someone runs this binary by hand.
    if std::process::id() != 1 {
        eprintln!("chvm-init must run as PID 1 inside a chvm guest");
        std::process::exit(1);
    }

    signal::install_panic_hook();
    signal::announce_exit_key();
    println!("[init] CHVM guest init starting...");

    // Set PATH early
    std::env::set_var("PATH", helpers::PATH_ENV);

    // Mount essential filesystems (fatal — /proc, /sys, /dev are required)
    if let Err(e) = mounts::mount_essential() {
        init_failed(&format!("cannot mount the essential filesystems: {e}"));
    }

    // Create device nodes
    if let Err(e) = devices::create_devices() {
        eprintln!("[init] Warning: Failed to create device nodes: {e}");
    }

    // Mount and switch to the configured rootfs unless we're already on it.
    if rootfs::should_mount_rootfs() {
        if let Err(e) = rootfs::mount_rootfs() {
            init_failed(&format!("cannot mount the root filesystem: {e}"));
        }
    } else {
        println!("[init] Rootfs already mounted by the kernel");
    }

    let config = cmdline_parser::load_config().unwrap_or_else(|e| init_failed(&e));

    root_resize::grow_root();

    // Load kernel modules needed for vsock and virtiofs. This must run before
    // the vsock server below (it binds AF_VSOCK) and before mount_volumes
    // (needs the virtiofs module).
    load_kernel_modules();

    // Block SIGCHLD on the main thread before spawning any threads that in
    // turn spawn children, so every thread (including the vsock server)
    // inherits the blocked mask and the reaper can catch SIGCHLD reliably
    // via sigtimedwait.
    signal::block_sigchld();

    // The reaper must run before the first child exists: exit codes are only
    // ever delivered through it.
    if !signal::spawn_thread("reaper", signal::run_reaper) {
        init_failed("cannot start the reaper thread");
    }

    // Mount volumes (needs virtiofs module loaded) and data disks. Without one of
    // them, the workload's data would silently go to the rootfs instead. For
    // the same reason this comes before the exec server: the host takes a VM
    // for started as soon as that answers.
    if let Err(e) = disks::mount_all(&config.mounts, &config.disks) {
        init_failed(&e);
    }

    // Before the vsock server, which passes input on to it.
    let stdio = workload::prepare(&config.stdio)
        .unwrap_or_else(|e| init_failed(&format!("cannot set up stdio: {e}")));

    // Start the vsock server in a background thread BEFORE configuring the
    // network. It only depends on the vsock module (loaded above), not on
    // eth0. Binding it first guarantees chvm exec/attach can connect even when
    // network setup degrades (e.g. a leaseless bridge): a DHCP attempt must
    // never gate the vsock path.
    signal::spawn_thread("exec-server", vsock_server::run_exec_server);

    // Serial rescue console: a /bin/sh on /dev/ttyS0, reachable from the host
    // via `chvm console` even when the main command, networking, or the vsock
    // path are broken. Best-effort — never blocks boot.
    signal::spawn_thread("serial-console", serial_console::run_rescue_shell);

    // Setup network (best-effort; a leaseless bridge degrades to a no-IP warning)
    if let Err(e) = network::setup_network() {
        eprintln!("[init] Warning: Failed to setup network: {e}");
    }

    // The second NIC of --network mycelium-host
    if let Err(e) = mycelium_link::setup() {
        eprintln!("[init] Warning: Failed to set up the mycelium address: {e}");
    }

    // Setup and spawn mycelium if configured
    match mycelium::setup_mycelium() {
        Ok(Some(config)) => {
            signal::spawn_thread("mycelium", move || mycelium::supervise(&config));
        }
        Ok(None) => {}
        Err(e) => eprintln!("[init] Warning: Failed to setup mycelium: {e}"),
    }

    // Set hostname
    unsafe {
        libc::sethostname(c"chvm".as_ptr(), 4);
    }

    // Execute the main process
    // Arguments may contain passwords, and more people can read the console log
    // than the VM's configuration.
    let program = config.cmd.first().map_or("", String::as_str);
    println!(
        "[init] Executing: {}",
        program.split_whitespace().next().unwrap_or_default()
    );
    let user = config.user.as_deref().map(user::resolve).transpose();
    let user = user.unwrap_or_else(|e| init_failed(&e));
    let home = user.as_ref().map_or("/root", |u| u.home.as_str());
    let env = helpers::build_env(home, &config.env);
    let mut cmd = helpers::user_command(&config.cmd, &env, &config.working_dir)
        .unwrap_or_else(|e| start_failed(&e));
    if let Some(user) = &user {
        stdio.give_to(user);
    }
    stdio.connect(&mut cmd);
    // Last, as what comes before may need root.
    if let Some(user) = &user {
        user.apply(&mut cmd);
    }

    workload::wait_for_terminal(&config.stdio);
    let exit_code = signal::run_workload(cmd).unwrap_or_else(|e| start_failed(&e));
    println!("[init] Main process exited with code {exit_code}");
    signal::poweroff(exit_code);
}

fn init_failed(message: &str) -> ! {
    signal::fail(signal::EXIT_INIT_FAILED, message)
}

fn start_failed(e: &std::io::Error) -> ! {
    let message = format!("cannot start the command: {e}");
    signal::fail(helpers::spawn_failure_code(e), &message)
}

fn version_requested() -> bool {
    std::env::args()
        .skip(1)
        .any(|arg| arg == "--version" || arg == "-V")
}

fn load_kernel_modules() {
    let modules_dir = std::path::Path::new("/lib/modules");
    if !modules_dir.exists() {
        return;
    }

    for module_file in helpers::GUEST_KERNEL_MODULES {
        let path = modules_dir.join(module_file);
        if !path.exists() {
            continue;
        }

        if let Ok(data) = std::fs::read(&path) {
            let result = unsafe {
                libc::syscall(
                    libc::SYS_init_module,
                    data.as_ptr(),
                    data.len(),
                    c"".as_ptr(),
                )
            };
            if result == 0 {
                println!("[init] Loaded module: {module_file}");
            } else {
                let errno = std::io::Error::last_os_error();
                // EEXIST means already loaded — not an error. Neither is a
                // module that the kernel has built in.
                if errno.raw_os_error() != Some(libc::EEXIST)
                    && !helpers::has_module_driver(module_file)
                {
                    eprintln!("[init] Warning: Failed to load {module_file}: {errno}");
                }
            }
        }
    }
}
