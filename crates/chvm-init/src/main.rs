mod cmdline_parser;
mod devices;
mod exec_handler;
pub(crate) mod helpers;
mod mounts;
mod mycelium;
mod network;
mod process;
mod root_resize;
mod rootfs;
mod serial_console;
mod shell_handler;
mod signal;
mod user;
mod vsock_server;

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
        eprintln!("[init] Fatal: Failed to mount essential filesystems: {e}");
        signal::poweroff(signal::EXIT_INIT_FAILED);
    }

    // Create device nodes
    if let Err(e) = devices::create_devices() {
        eprintln!("[init] Warning: Failed to create device nodes: {e}");
    }

    // Mount and switch to the configured rootfs unless we're already on it.
    if rootfs::should_mount_rootfs() {
        if let Err(e) = rootfs::mount_rootfs() {
            eprintln!("[init] Error mounting rootfs: {e}");
            signal::poweroff(signal::EXIT_INIT_FAILED);
        }
    } else {
        println!("[init] Rootfs already mounted by the kernel");
    }

    let config = match cmdline_parser::load_config() {
        Ok(config) => config,
        Err(e) => {
            eprintln!("[init] Fatal: {e}");
            signal::poweroff(signal::EXIT_INIT_FAILED);
        }
    };

    root_resize::grow_root();

    // Load kernel modules needed for vsock and virtiofs. This must run before
    // the vsock servers below (they bind AF_VSOCK) and before mount_volumes
    // (needs the virtiofs module).
    load_kernel_modules();

    // Block SIGCHLD on the main thread before spawning any threads that in
    // turn spawn children, so every thread (including the vsock servers)
    // inherits the blocked mask and the reaper can catch SIGCHLD reliably
    // via sigtimedwait.
    signal::block_sigchld();

    // The reaper must run before the first child exists: exit codes are only
    // ever delivered through it.
    if !signal::spawn_thread("reaper", signal::run_reaper) {
        signal::poweroff(signal::EXIT_INIT_FAILED);
    }

    // Mount additional volumes (needs virtiofs module loaded). Without one of
    // them, the workload's data would silently go to the rootfs instead. For
    // the same reason this comes before the exec server: the host takes a VM
    // for started as soon as that answers.
    if let Err(e) = mounts::mount_volumes(&config.mounts) {
        eprintln!("[init] Fatal: {e}");
        signal::poweroff(signal::EXIT_INIT_FAILED);
    }

    // Start vsock servers in background threads BEFORE configuring the
    // network. The exec/shell servers only depend on the vsock module (loaded
    // above), not on eth0. Binding them first guarantees chvm exec/attach can
    // connect even when network setup degrades (e.g. a leaseless bridge): a
    // DHCP attempt must never gate the vsock path.
    signal::spawn_thread("exec-server", vsock_server::run_exec_server);
    signal::spawn_thread("shell-server", vsock_server::run_shell_server);

    // Serial rescue console: a /bin/sh on /dev/ttyS0, reachable from the host
    // via `chvm console` even when the main command, networking, or the vsock
    // path are broken. Best-effort — never blocks boot.
    signal::spawn_thread("serial-console", serial_console::run_rescue_shell);

    // Setup network (best-effort; a leaseless bridge degrades to a no-IP warning)
    if let Err(e) = network::setup_network() {
        eprintln!("[init] Warning: Failed to setup network: {e}");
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
    let user = match config.user.as_deref().map(user::resolve).transpose() {
        Ok(user) => user,
        Err(e) => {
            eprintln!("[init] Fatal: {e}");
            signal::poweroff(signal::EXIT_INIT_FAILED);
        }
    };
    let home = user.as_ref().map_or("/root", |u| u.home.as_str());
    let env = helpers::build_env(home, &config.env);
    let mut cmd = match helpers::user_command(&config.cmd, &env, &config.working_dir) {
        Ok(cmd) => cmd,
        Err(e) => {
            eprintln!("[init] Failed to start process: {e}");
            signal::poweroff(helpers::spawn_failure_code(&e));
        }
    };
    if let Some(user) = &user {
        user.own_stdio();
        user.apply(&mut cmd);
    }
    cmd.stdin(std::process::Stdio::inherit());
    cmd.stdout(std::process::Stdio::inherit());
    cmd.stderr(std::process::Stdio::inherit());

    match signal::run_workload(&mut cmd) {
        Ok(exit_code) => {
            println!("[init] Main process exited with code {exit_code}");
            signal::poweroff(exit_code);
        }
        Err(e) => {
            eprintln!("[init] Failed to start process: {e}");
            signal::poweroff(helpers::spawn_failure_code(&e));
        }
    }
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
