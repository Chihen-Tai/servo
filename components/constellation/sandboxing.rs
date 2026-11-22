/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

use std::ffi::OsStr;
use std::{env, process};

#[cfg(all(
    not(target_os = "macos"),
    not(target_os = "windows"),
    not(target_os = "ios"),
    not(target_os = "android"),
    not(target_env = "ohos"),
    not(target_arch = "arm"),
    not(target_arch = "aarch64"),
    not(target_arch = "riscv32"),
    not(target_arch = "riscv64")
))]
use gaol::profile::{Operation, PathPattern, Profile};
use serde::{Deserialize, Serialize};
use servo_config::opts::Opts;
use servo_config::prefs::Preferences;

use crate::event_loop::NewScriptEventLoopProcessInfo;
use crate::serviceworker::ServiceWorkerUnprivilegedContent;

#[derive(Deserialize, Serialize)]
#[expect(clippy::large_enum_variant)]
pub enum UnprivilegedContent {
    ScriptEventLoop(NewScriptEventLoopProcessInfo),
    ServiceWorker(ServiceWorkerUnprivilegedContent),
}

impl UnprivilegedContent {
    pub fn opts(&self) -> Opts {
        match self {
            UnprivilegedContent::ScriptEventLoop(content) => content.opts.clone(),
            UnprivilegedContent::ServiceWorker(content) => content.opts.clone(),
        }
    }

    pub fn prefs(&self) -> &Preferences {
        match self {
            UnprivilegedContent::ScriptEventLoop(content) => &content.prefs,
            UnprivilegedContent::ServiceWorker(content) => &content.prefs,
        }
    }
}

/// Make this content process exit as soon as its parent (the main process) dies, even when the
/// parent is SIGKILLed and never closes its IPC channels. Call before anything else.
#[cfg(target_os = "macos")]
#[allow(unsafe_code)]
pub fn exit_when_parent_dies() {
    let parent = unsafe { libc::getppid() };
    if parent == 1 {
        unsafe { libc::_exit(0) };
    }
    let kq = unsafe { libc::kqueue() };
    if kq < 0 {
        return log::error!("kqueue failed; content process will not notice parent death");
    }
    let change = libc::kevent {
        ident: parent as usize,
        filter: libc::EVFILT_PROC,
        flags: libc::EV_ADD | libc::EV_ONESHOT,
        fflags: libc::NOTE_EXIT,
        data: 0,
        udata: std::ptr::null_mut(),
    };
    // Register before spawning the thread so that a parent dying in between is not missed:
    // registering on an already-dead pid fails with ESRCH.
    if unsafe { libc::kevent(kq, &change, 1, std::ptr::null_mut(), 0, std::ptr::null()) } < 0 {
        unsafe { libc::_exit(0) };
    }
    let _ = std::thread::Builder::new()
        .name("ParentWatch".into())
        .spawn(move || {
            let mut event: libc::kevent = unsafe { std::mem::zeroed() };
            loop {
                let n = unsafe {
                    libc::kevent(kq, std::ptr::null(), 0, &mut event, 1, std::ptr::null())
                };
                if n > 0 ||
                    (n < 0 && std::io::Error::last_os_error().raw_os_error() != Some(libc::EINTR))
                {
                    // _exit: the parent is gone, so there is nothing to flush or tell anyone.
                    unsafe { libc::_exit(0) };
                }
            }
        });
}

#[cfg(target_os = "linux")]
#[allow(unsafe_code)]
pub fn exit_when_parent_dies() {
    let parent = unsafe { libc::getppid() };
    unsafe { libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGKILL) };
    if unsafe { libc::getppid() } != parent || parent == 1 {
        unsafe { libc::_exit(0) };
    }
}

#[cfg(not(any(target_os = "macos", target_os = "linux")))]
pub fn exit_when_parent_dies() {}

/// The Seatbelt profile for content processes on macOS, adapted from Gecko's
/// `security/sandbox/mac/SandboxPolicyContent.h` (MPL-2.0) at its strictest level (3): no file
/// writes, no network (net lives in the main process), file reads only for the system, the
/// application, fonts and Servo's resources, and only the Mach services that CoreText,
/// CoreAudio and VideoToolbox need. IPC with the main process uses Mach ports that were
/// exchanged before the sandbox was entered, so it needs no rule.
#[cfg(target_os = "macos")]
#[allow(unsafe_code)]
pub fn content_process_sandbox_profile() -> String {
    use std::collections::BTreeSet;
    use std::ffi::CStr;
    use std::path::{Path, PathBuf};

    use embedder_traits::resources;

    fn quote(path: &Path) -> String {
        let path = path.to_string_lossy();
        format!("\"{}\"", path.replace('\\', "\\\\").replace('"', "\\\""))
    }

    let home = PathBuf::from(env::var_os("HOME").unwrap_or_default());
    let exe = env::current_exe()
        .and_then(|exe| exe.canonicalize())
        .unwrap_or_default();
    // The whole bundle when packaged (Ferrate.app/Contents/MacOS/servoshell), else the
    // directory of the binary (target/release, which holds lib/ with GStreamer).
    let app = exe
        .ancestors()
        .find(|dir| dir.extension().is_some_and(|ext| ext == "app"))
        .or(exe.parent())
        .map(Path::to_path_buf)
        .unwrap_or_default();

    // Code may be mapped from the system, the app, and wherever the already loaded dylibs
    // live (the conda prefix in development builds).
    let mut code_dirs = BTreeSet::from([PathBuf::from("/System"), PathBuf::from("/usr/lib"), app]);
    unsafe extern "C" {
        fn _dyld_image_count() -> u32;
        fn _dyld_get_image_name(index: u32) -> *const libc::c_char;
    }
    for index in 0..unsafe { _dyld_image_count() } {
        let name = unsafe { _dyld_get_image_name(index) };
        if name.is_null() {
            continue;
        }
        let path = PathBuf::from(unsafe { CStr::from_ptr(name) }.to_string_lossy().as_ref());
        if let Some(dir) = path.parent() &&
            !code_dirs.iter().any(|known| dir.starts_with(known))
        {
            code_dirs.insert(dir.to_path_buf());
        }
    }

    let mut read_files: Vec<PathBuf> = resources::sandbox_access_files();
    let mut read_dirs: Vec<PathBuf> = resources::sandbox_access_files_dirs();
    for dir in ["/Library/Fonts", "/Library/Application Support/Apple/Fonts"] {
        read_dirs.push(dir.into());
    }
    // The GStreamer registry the main process keeps up to date (read only here).
    read_dirs.push(
        env::var_os("XDG_CACHE_HOME")
            .map(PathBuf::from)
            .unwrap_or_else(|| home.join(".cache"))
            .join("gstreamer-1.0"),
    );
    for dir in [
        "Library/Fonts",
        "Library/Colors",
        "Library/ColorSync/Profiles",
        "Library/Keyboard Layouts",
        "Library/Input Methods",
        "Library/Spelling",
    ] {
        read_dirs.push(home.join(dir));
    }
    for file in [
        "Library/Preferences/.GlobalPreferences.plist",
        "Library/Preferences/com.apple.universalaccess.plist",
        ".CFUserTextEncoding",
    ] {
        read_files.push(home.join(file));
    }
    let mut cache_dir = [0 as libc::c_char; 1024];
    if unsafe {
        libc::confstr(
            libc::_CS_DARWIN_USER_CACHE_DIR,
            cache_dir.as_mut_ptr(),
            cache_dir.len(),
        )
    } > 0
    {
        let dir = unsafe { CStr::from_ptr(cache_dir.as_ptr()) }.to_string_lossy();
        read_dirs.push(Path::new(dir.as_ref()).join("com.apple.FontRegistry"));
    }

    let mut profile = String::from(CONTENT_SANDBOX_PROFILE);
    let rule = |profile: &mut String, rule: &str, kind: &str, paths: &mut dyn Iterator<Item = &PathBuf>| {
        let paths: Vec<String> = paths
            .map(|path| format!("({kind} {})", quote(path)))
            .collect();
        if !paths.is_empty() {
            profile.push_str(&format!("({rule}\n  {})\n", paths.join("\n  ")));
        }
    };
    rule(&mut profile, "allow file-map-executable file-read*", "subpath", &mut code_dirs.iter());
    rule(&mut profile, "allow file-read*", "subpath", &mut read_dirs.iter());
    rule(&mut profile, "allow file-read*", "literal", &mut read_files.iter());
    profile.push_str(&format!(
        "(allow file-read* (regex #\"^{}/Library/Preferences/ByHost/\\.GlobalPreferences.*\"))\n",
        regex_quote(&home.to_string_lossy())
    ));
    profile
}

#[cfg(target_os = "macos")]
fn regex_quote(text: &str) -> String {
    text.chars()
        .flat_map(|c| {
            let escape = "\\^$.|?*+()[]{}\"".contains(c);
            escape.then_some('\\').into_iter().chain(std::iter::once(c))
        })
        .collect()
}

/// Enter the content process sandbox. Everything that must open files or look up Mach
/// services that the profile does not allow (GStreamer plugin loading, the IPC handshake) has
/// to happen before this call. Fails closed: a process that cannot be sandboxed exits.
#[cfg(target_os = "macos")]
#[allow(unsafe_code)]
pub fn activate_content_sandbox() {
    unsafe extern "C" {
        fn sandbox_init(
            profile: *const libc::c_char,
            flags: u64,
            errorbuf: *mut *mut libc::c_char,
        ) -> libc::c_int;
        fn sandbox_free_error(errorbuf: *mut libc::c_char);
    }
    let profile = content_process_sandbox_profile();
    log::debug!("Content sandbox profile:\n{profile}");
    let profile = std::ffi::CString::new(profile).expect("NUL in sandbox profile");
    let mut error = std::ptr::null_mut();
    if unsafe { sandbox_init(profile.as_ptr(), 0, &mut error) } != 0 {
        let message = unsafe { std::ffi::CStr::from_ptr(error) }.to_string_lossy();
        log::error!("Failed to enter the content sandbox: {message}");
        unsafe { sandbox_free_error(error) };
        process::exit(1);
    }
}

/// The fixed part of the content profile. Path rules that depend on the machine are appended
/// by [`content_process_sandbox_profile`].
#[cfg(target_os = "macos")]
const CONTENT_SANDBOX_PROFILE: &str = r#"(version 1)
(deny default)
(deny process-info*)
(deny nvram*)
(deny iokit-get-properties)
(deny file-map-executable)

(allow file-read* (require-all (file-mode #o0004)
  (require-any (subpath "/Library/Filesystems/NetFSPlugins") (subpath "/usr/share"))))
(allow file-read-metadata (subpath "/"))
(allow file-read*
  (subpath "/private/var/db/timezone")
  (subpath "/usr/share/zoneinfo")
  (subpath "/usr/share/zoneinfo.default")
  (literal "/private/etc/localtime")
  (literal "/dev/autofs_nowait")
  (literal "/dev/random")
  (literal "/dev/urandom")
  (literal "/")
  (subpath "/Library/ColorSync/Profiles")
  (subpath "/Library/Spelling")
  (literal "/Library/Preferences/.GlobalPreferences.plist")
  (literal "/Library/Preferences/com.apple.HIToolbox.plist"))
(allow file-read* file-write-data (literal "/dev/null") (literal "/dev/zero"))
(allow file-read* file-write-data file-ioctl (literal "/dev/dtracehelper"))

(allow process-info-pidinfo process-info-setcontrol (target self))
(allow signal (target self))

(allow sysctl-read
  (sysctl-name-regex #"^sysctl\.")
  (sysctl-name "kern.ostype")
  (sysctl-name "kern.osversion")
  (sysctl-name "kern.osrelease")
  (sysctl-name "kern.version")
  (sysctl-name "kern.tcsm_available")
  (sysctl-name "kern.tcsm_enable")
  (sysctl-name "kern.hv_vmm_present")
  (sysctl-name "kern.osproductversion")
  (sysctl-name "kern.osvariant_status")
  (sysctl-name "hw.machine")
  (sysctl-name "hw.memsize")
  (sysctl-name "hw.model")
  (sysctl-name "hw.ncpu")
  (sysctl-name "hw.activecpu")
  (sysctl-name "hw.byteorder")
  (sysctl-name "hw.pagesize_compat")
  (sysctl-name "hw.logicalcpu")
  (sysctl-name "hw.logicalcpu_max")
  (sysctl-name "hw.perflevel0.logicalcpu_max")
  (sysctl-name "hw.perflevel1.logicalcpu_max")
  (sysctl-name "hw.physicalcpu_max")
  (sysctl-name "hw.cpufrequency")
  (sysctl-name "hw.cpufrequency_max")
  (sysctl-name "hw.l2cachesize")
  (sysctl-name "hw.l3cachesize")
  (sysctl-name "hw.cachelinesize")
  (sysctl-name "hw.cachelinesize_compat")
  (sysctl-name "hw.tbfrequency_compat")
  (sysctl-name "hw.vectorunit")
  (sysctl-name-prefix "hw.optional.")
  (sysctl-name-prefix "hw.perflevel")
  (sysctl-name "machdep.cpu.brand_string"))
(allow sysctl-write (sysctl-name "kern.tcsm_enable"))

; Preferences (CFPreferences), launch services, directory info.
(allow ipc-posix-shm-read-data ipc-posix-shm-write-data (ipc-posix-name-regex #"^CFPBS:"))
(allow ipc-posix-shm-read-data (ipc-posix-name-regex #"^apple\.cfprefs\..*"))
(allow user-preference-read
  (preference-domain "com.apple.HIToolbox")
  (preference-domain "com.apple.ATS")
  (preference-domain "com.apple.opengl"))
(allow mach-lookup
  (global-name "com.apple.cfprefsd.agent")
  (global-name "com.apple.cfprefsd.daemon")
  (global-name "com.apple.system.opendirectoryd.libinfo")
  (global-name "com.apple.CoreServices.coreservicesd")
  (global-name "com.apple.coreservices.launchservicesd")
  (global-name "com.apple.lsd.mapdb")
  (global-name "com.apple.trustd.agent"))

; Fonts (CoreText). Font managers hand out sandbox extensions for fonts elsewhere.
(allow file-read* (extension "com.apple.app-sandbox.read"))
(allow mach-lookup
  (global-name "com.apple.fonts")
  (global-name "com.apple.FontServer")
  (global-name "com.apple.FontObjectsServer"))

; Media: GStreamer runs in the content process. VideoToolbox decodes in an XPC service and
; hands back IOSurfaces; CoreAudio output goes through coreaudiod.
(allow mach-lookup
  (xpc-service-name "com.apple.coremedia.videodecoder")
  (xpc-service-name "com.apple.coremedia.videoencoder")
  (global-name "com.apple.audio.AudioComponentRegistrar")
  (global-name "com.apple.audio.coreaudiod")
  (global-name "com.apple.audio.audiohald"))
(allow ipc-posix-shm-read* ipc-posix-shm-write-data (ipc-posix-name-regex #"^AudioIO"))
(allow file-read* (subpath "/Library/Audio/Plug-Ins"))
(allow iokit-open
  (iokit-user-client-class "IOAudioEngineUserClient")
  (iokit-user-client-class "IOSurfaceRootUserClient")
  (iokit-user-client-class "IOSurfaceSendRight"))
(allow iokit-get-properties
  (iokit-property "IOGVACodec")
  (iokit-property "IOGVAHEVCDecode")
  (iokit-property "IOAVDAV1DecodeCapabilities")
  (iokit-property "IOVARendererID")
  (iokit-property "MetalPluginName")
  (iokit-property "MetalPluginClassName"))
"#;

/// Our content process sandbox profile on Linux. As restrictive as possible.
#[cfg(all(
    not(target_os = "macos"),
    not(target_os = "windows"),
    not(target_os = "ios"),
    not(target_os = "android"),
    not(target_env = "ohos"),
    not(target_arch = "arm"),
    not(target_arch = "aarch64"),
    not(target_arch = "riscv32"),
    not(target_arch = "riscv64")
))]
pub fn content_process_sandbox_profile() -> Profile {
    use std::path::PathBuf;

    use embedder_traits::resources;

    let mut operations = vec![Operation::FileReadAll(PathPattern::Literal(PathBuf::from(
        "/dev/urandom",
    )))];

    operations.extend(
        resources::sandbox_access_files()
            .into_iter()
            .map(|p| Operation::FileReadAll(PathPattern::Literal(p))),
    );
    operations.extend(
        resources::sandbox_access_files_dirs()
            .into_iter()
            .map(|p| Operation::FileReadAll(PathPattern::Subpath(p))),
    );

    Profile::new(operations).expect("Failed to create sandbox profile!")
}

#[cfg(any(
    target_os = "windows",
    target_os = "ios",
    target_os = "android",
    target_env = "ohos",
    target_arch = "arm",
    target_arch = "riscv32",
    target_arch = "riscv64",

    // exclude apple arm devices
    all(target_arch = "aarch64", not(target_os = "macos"))
))]
pub fn content_process_sandbox_profile() {
    log::error!("Sandboxed multiprocess is not supported on this platform.");
    process::exit(1);
}

#[cfg(any(
    target_os = "macos",
    target_os = "windows",
    target_os = "android",
    target_env = "ohos",
    target_arch = "arm",
    target_arch = "aarch64",
    target_arch = "riscv32",
    target_arch = "riscv64"
))]
pub fn spawn_multiprocess(
    content: UnprivilegedContent,
) -> Result<crate::process_manager::Process, ipc_channel::IpcError> {
    use ipc_channel::ipc::{IpcOneShotServer, IpcSender};
    // Note that this function can panic, due to process creation,
    // avoiding this panic would require a mechanism for dealing
    // with low-resource scenarios.
    let (server, token) = IpcOneShotServer::<IpcSender<UnprivilegedContent>>::new()
        .expect("Failed to create IPC one-shot server.");

    let path_to_self = env::current_exe().expect("Failed to get current executor.");
    let mut child_process = process::Command::new(path_to_self);
    setup_common(&mut child_process, token);

    #[allow(clippy::zombie_processes)]
    let child = child_process
        .spawn()
        .expect("Failed to start unsandboxed child process!");

    let (_receiver, sender) = server.accept().expect("Server failed to accept.");
    sender.send(content)?;

    Ok(crate::process_manager::Process::Unsandboxed(child))
}

#[cfg(all(
    not(target_os = "macos"),
    not(target_os = "windows"),
    not(target_os = "ios"),
    not(target_os = "android"),
    not(target_env = "ohos"),
    not(target_arch = "arm"),
    not(target_arch = "aarch64"),
    not(target_arch = "riscv32"),
    not(target_arch = "riscv64")
))]
pub fn spawn_multiprocess(
    content: UnprivilegedContent,
) -> Result<crate::process_manager::Process, ipc_channel::IpcError> {
    use gaol::sandbox::{self, Sandbox, SandboxMethods};
    use ipc_channel::ipc::{IpcOneShotServer, IpcSender};

    // TODO: Move this impl out of the function. It is only currently here to avoid
    // duplicating the feature flagging.
    #[allow(non_local_definitions)]
    impl CommandMethods for gaol::sandbox::Command {
        fn arg<T>(&mut self, arg: T)
        where
            T: AsRef<OsStr>,
        {
            self.arg(arg);
        }

        fn env<T, U>(&mut self, key: T, val: U)
        where
            T: AsRef<OsStr>,
            U: AsRef<OsStr>,
        {
            self.env(key, val);
        }
    }

    // Note that this function can panic, due to process creation,
    // avoiding this panic would require a mechanism for dealing
    // with low-resource scenarios.
    let (server, token) = IpcOneShotServer::<IpcSender<UnprivilegedContent>>::new()
        .expect("Failed to create IPC one-shot server.");

    // If there is a sandbox, use the `gaol` API to create the child process.
    let process = if content.opts().sandbox {
        let mut command = sandbox::Command::me().expect("Failed to get current sandbox.");
        setup_common(&mut command, token);

        let profile = content_process_sandbox_profile();
        crate::process_manager::Process::Sandboxed(
            Sandbox::new(profile)
                .start(&mut command)
                .expect("Failed to start sandboxed child process!")
                .pid as u32,
        )
    } else {
        let path_to_self = env::current_exe().expect("Failed to get current executor.");
        let mut child_process = process::Command::new(path_to_self);
        setup_common(&mut child_process, token);

        crate::process_manager::Process::Unsandboxed(
            child_process
                .spawn()
                .expect("Failed to start unsandboxed child process!"),
        )
    };

    let (_receiver, sender) = server.accept().expect("Server failed to accept.");
    sender.send(content)?;

    Ok(process)
}

#[cfg(target_os = "ios")]
pub fn spawn_multiprocess(_content: UnprivilegedContent) -> Result<Process, Error> {
    log::error!("Multiprocess is not supported on iOS.");
    process::exit(1);
}

fn setup_common<C: CommandMethods>(command: &mut C, token: String) {
    C::arg(command, "--content-process");
    C::arg(command, token);

    if let Ok(value) = env::var("RUST_BACKTRACE") {
        C::env(command, "RUST_BACKTRACE", value);
    }

    if let Ok(value) = env::var("RUST_LOG") {
        C::env(command, "RUST_LOG", value);
    }
}

/// A trait to unify commands launched as multiprocess with or without a sandbox.
trait CommandMethods {
    /// A command line argument.
    fn arg<T>(&mut self, arg: T)
    where
        T: AsRef<OsStr>;

    /// An environment variable.
    fn env<T, U>(&mut self, key: T, val: U)
    where
        T: AsRef<OsStr>,
        U: AsRef<OsStr>;
}

impl CommandMethods for process::Command {
    fn arg<T>(&mut self, arg: T)
    where
        T: AsRef<OsStr>,
    {
        self.arg(arg);
    }

    fn env<T, U>(&mut self, key: T, val: U)
    where
        T: AsRef<OsStr>,
        U: AsRef<OsStr>,
    {
        self.env(key, val);
    }
}
