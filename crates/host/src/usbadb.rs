//! Talks to the tablet's adbd directly over USB, without adb.exe or any local network socket.
//! This removes two processes' worth of hops from the pen's path. It's the same protocol and the
//! same authorization adb.exe uses, so it needs adb.exe's server to be stopped: only one program
//! can hold the USB interface.

use std::io::{self, Read, Write};
use std::mem::{size_of, zeroed};
use std::net::{Ipv4Addr, TcpStream};
use std::ptr::{null, null_mut};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use rsa::{Pkcs1v15Sign, PrivateKey};
use sha1::Sha1;
use windows_sys::core::GUID;
use windows_sys::Win32::Devices::DeviceAndDriverInstallation::*;
use windows_sys::Win32::Devices::Usb::*;
use windows_sys::Win32::Foundation::*;
use windows_sys::Win32::Storage::FileSystem::*;

use osutab_core::{DownFrame, Hello, UpFrame, DOWN_FRAME_LEN, PROTOCOL_VERSION};

use crate::adbkey::AdbKey;
use crate::mapping::Rotation;

const A_CNXN: u32 = 0x4e58_4e43;
const A_AUTH: u32 = 0x4854_5541;
const A_OPEN: u32 = 0x4e45_504f;
const A_OKAY: u32 = 0x5941_4b4f;
const A_CLSE: u32 = 0x4553_4c43;
const A_WRTE: u32 = 0x4554_5257;
// This version lets both sides skip payload checksums.
const A_VERSION: u32 = 0x0100_0001;
const MAX_PAYLOAD: u32 = 1024 * 1024;
const AUTH_TOKEN: u32 = 1;
const AUTH_SIGNATURE: u32 = 2;
const AUTH_RSAPUBLICKEY: u32 = 3;
const HEADER_LEN: usize = 24;
const READ_BUFFER: usize = 64 * 1024;
// WinUSB's policy numbers, from winusbio.h.
const AUTO_CLEAR_STALL: u32 = 0x02;
const PIPE_TRANSFER_TIMEOUT: u32 = 0x03;
// Windows' error for a read that ran out of time.
const ERROR_SEM_TIMEOUT_CODE: i32 = 121;
// How often to check back while the tablet shows its "Allow USB debugging?" prompt, and how long
// to keep it up before asking again.
const PROMPT_POLL_MS: u32 = 500;
const PROMPT_LIMIT: Duration = Duration::from_secs(60);
// The largest piece of a file in one message of adb's file transfer protocol.
const SYNC_DATA_MAX: usize = 64 * 1024;
const TEMP_APK: &str = "/data/local/tmp/osutab-install.apk";
// Until the helper answers, a silent tablet shouldn't block forever.
const SETUP_TIMEOUT_MS: u32 = 3000;
const OPEN_RETRY: Duration = Duration::from_secs(3);
const HELPER_STREAM: u32 = 1;
const REVERSE_STREAM: u32 = 2;
const PEN_STREAM: u32 = 3;
const STAMPS_STREAM: u32 = 4;
const TABLET_COMMAND_STREAM: u32 = 5;
const LAST_COMMAND_STREAM: u32 = 6;
const SYNC_STREAM: u32 = 7;
const SETUP_STREAM: u32 = 8;
const STOP_HELPER_STREAM: u32 = 9;
const LAST_COMMAND_TIMEOUT_MS: u32 = 1000;
const FIRST_APP_STREAM: u32 = 100;
// Windows' errors for a file something else has open.
const ERROR_ACCESS_DENIED_CODE: i32 = 5;
const ERROR_SHARING_VIOLATION_CODE: i32 = 32;
const APP_WRITE_TIMEOUT: Duration = Duration::from_millis(200);

// WinUSB's generic device interface, which is how this tablet's ADB interface registers.
const GUID_WINUSB_DEVICE: GUID = GUID::from_u128(0xdee824ef_729b_4a0e_9c14_b7117d33a817);
const GUID_ADB_DEVICE: GUID = GUID::from_u128(0xf72fe0d4_cbcb_407d_8814_9ed673d0dd6b);

/// One adb message. Its 24-byte header goes in one USB transfer and its payload in the next.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Header {
    pub command: u32,
    pub arg0: u32,
    pub arg1: u32,
    pub data_length: u32,
}

impl Header {
    pub fn encode(&self) -> [u8; HEADER_LEN] {
        let mut b = [0u8; HEADER_LEN];
        b[0..4].copy_from_slice(&self.command.to_le_bytes());
        b[4..8].copy_from_slice(&self.arg0.to_le_bytes());
        b[8..12].copy_from_slice(&self.arg1.to_le_bytes());
        b[12..16].copy_from_slice(&self.data_length.to_le_bytes());
        // Bytes 16..20 are the checksum, which A_VERSION leaves at zero.
        b[20..24].copy_from_slice(&(self.command ^ 0xffff_ffff).to_le_bytes());
        b
    }

    pub fn decode(b: &[u8]) -> Option<Header> {
        if b.len() != HEADER_LEN {
            return None;
        }
        let word = |i: usize| u32::from_le_bytes(b[i..i + 4].try_into().unwrap());
        (word(0) ^ 0xffff_ffff == word(20)).then(|| Header {
            command: word(0),
            arg0: word(4),
            arg1: word(8),
            data_length: word(12),
        })
    }
}

/// True for the path of a Samsung tablet's ADB interface. `android_interface` says whether Windows
/// listed it as an Android device interface. adbd asks Windows for that itself, so on a PC without
/// Samsung's driver, that's how its ADB interface shows up, with nothing else in its name. Samsung's
/// driver also names the interface "adb" in its path.
pub fn is_adb_interface(path: &str, android_interface: bool) -> bool {
    let path = path.to_lowercase();
    path.contains("vid_04e8") && (android_interface || path.contains("adb"))
}

fn interface_paths(guid: &GUID) -> Vec<Vec<u16>> {
    let mut paths = Vec::new();
    unsafe {
        let set = SetupDiGetClassDevsW(guid, null(), null_mut(), DIGCF_PRESENT | DIGCF_DEVICEINTERFACE);
        if set as isize == -1 {
            return paths;
        }
        let mut index = 0;
        loop {
            let mut data: SP_DEVICE_INTERFACE_DATA = zeroed();
            data.cbSize = size_of::<SP_DEVICE_INTERFACE_DATA>() as u32;
            if SetupDiEnumDeviceInterfaces(set, null(), guid, index, &mut data) == 0 {
                break;
            }
            index += 1;
            let mut needed = 0u32;
            SetupDiGetDeviceInterfaceDetailW(set, &data, null_mut(), 0, &mut needed, null_mut());
            // The detail struct starts with its size field, and is aligned for that.
            let mut buffer = vec![0u64; (needed as usize).div_ceil(8) + 1];
            let detail = buffer.as_mut_ptr() as *mut SP_DEVICE_INTERFACE_DETAIL_DATA_W;
            (*detail).cbSize = size_of::<SP_DEVICE_INTERFACE_DETAIL_DATA_W>() as u32;
            if SetupDiGetDeviceInterfaceDetailW(set, &data, detail, needed, null_mut(), null_mut()) != 0 {
                let start = std::ptr::addr_of!((*detail).DevicePath) as *const u16;
                let len = (0..).take_while(|&i| *start.add(i) != 0).count();
                let mut path = std::slice::from_raw_parts(start, len).to_vec();
                path.push(0);
                paths.push(path);
            }
        }
        SetupDiDestroyDeviceInfoList(set);
    }
    paths
}

fn find_adb_interface() -> Option<Vec<u16>> {
    [(GUID_ADB_DEVICE, true), (GUID_WINUSB_DEVICE, false)].iter().find_map(|(guid, android_interface)| {
        interface_paths(guid)
            .into_iter()
            .find(|p| is_adb_interface(&String::from_utf16_lossy(&p[..p.len() - 1]), *android_interface))
    })
}

/// What's plugged in, as far as adb goes. It starts no programs, so it can be asked often.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AdbInterface {
    /// A tablet this program can talk to directly.
    Tablet,
    /// Some other adb device, which needs adb.exe.
    Other,
    Nothing,
}

pub fn adb_interface() -> AdbInterface {
    if find_adb_interface().is_some() {
        return AdbInterface::Tablet;
    }
    let is_adb = |path: &Vec<u16>| String::from_utf16_lossy(path).to_lowercase().contains("adb");
    if !interface_paths(&GUID_ADB_DEVICE).is_empty() || interface_paths(&GUID_WINUSB_DEVICE).iter().any(is_adb) {
        AdbInterface::Other
    } else {
        AdbInterface::Nothing
    }
}

/// Why a start without adb.exe didn't work.
#[derive(Debug)]
pub enum QuickStartError {
    /// Putting this build's helper or app on the tablet failed.
    SetupFailed(io::Error),
    /// Something else holds the USB interface, most likely an adb server.
    Busy,
    /// The tablet is showing its "Allow USB debugging?" prompt, or it was turned down.
    Unauthorized,
    /// Possibly just a tablet that's still starting up its USB connection.
    Failed(io::Error),
}

impl From<io::Error> for QuickStartError {
    fn from(e: io::Error) -> Self {
        if e.kind() == io::ErrorKind::PermissionDenied {
            QuickStartError::Unauthorized
        } else {
            QuickStartError::Failed(e)
        }
    }
}

/// Everything a start without adb.exe needs.
pub struct QuickStart<'a> {
    pub helper_args: &'a str,
    pub app_port: u16,
    /// This build's helper and app, put on the tablet if what's there differs.
    pub helper: &'a std::path::Path,
    pub app: Option<&'a std::path::Path>,
    pub stamps: &'a [String],
    /// Runs alongside the helper, so bringing up the tablet's screen never holds up the pen.
    pub tablet_command: Option<&'a str>,
    /// Asks the tablet which way its screen faces, for when the pen follows it.
    pub read_rotation: bool,
}

/// What a start without adb.exe found along the way.
pub struct QuickStarted {
    pub link: DirectLink,
    pub hello: Hello,
    pub rotation: Option<Rotation>,
    /// True if the tablet needed this build's helper or app, and got it.
    pub set_up: bool,
}

/// The USB bulk pipes of the ADB interface. Reads and writes can run on different threads.
pub struct UsbPipes {
    device: HANDLE,
    winusb: WINUSB_INTERFACE_HANDLE,
    pipe_in: u8,
    pipe_out: u8,
    usb3: bool,
    send_lock: Mutex<()>,
}

// WinUSB allows concurrent use of different pipes from different threads.
unsafe impl Send for UsbPipes {}
unsafe impl Sync for UsbPipes {}

impl UsbPipes {
    pub fn open() -> io::Result<UsbPipes> {
        let path =
            find_adb_interface().ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "no ADB interface found"))?;
        unsafe {
            let device = CreateFileW(
                path.as_ptr(),
                GENERIC_READ | GENERIC_WRITE,
                FILE_SHARE_READ | FILE_SHARE_WRITE,
                null(),
                OPEN_EXISTING,
                FILE_ATTRIBUTE_NORMAL | FILE_FLAG_OVERLAPPED,
                null_mut(),
            );
            if device == INVALID_HANDLE_VALUE {
                return Err(io::Error::last_os_error());
            }
            let mut winusb: WINUSB_INTERFACE_HANDLE = null_mut();
            if WinUsb_Initialize(device, &mut winusb) == 0 {
                let e = io::Error::last_os_error();
                CloseHandle(device);
                return Err(e);
            }
            let mut pipes =
                UsbPipes { device, winusb, pipe_in: 0, pipe_out: 0, usb3: false, send_lock: Mutex::new(()) };
            let mut info: WINUSB_PIPE_INFORMATION = zeroed();
            let mut index = 0;
            while WinUsb_QueryPipe(winusb, 0, index, &mut info) != 0 {
                if info.PipeType == UsbdPipeTypeBulk {
                    if info.PipeId & 0x80 != 0 {
                        // The USB standard sets this size, so it reveals the link's speed.
                        pipes.usb3 = info.MaximumPacketSize >= 1024;
                        pipes.pipe_in = info.PipeId;
                    } else {
                        pipes.pipe_out = info.PipeId;
                    }
                }
                index += 1;
            }
            if pipes.pipe_in == 0 || pipes.pipe_out == 0 {
                return Err(io::Error::other("the ADB interface has no bulk pipes"));
            }
            // A transfer error leaves a pipe halted, and WinUSB keeps it that way until someone resets
            // it, so every later read fails. That's how a single error used to end every quick
            // reconnect. Resetting both also puts the two sides' packet counters back in step.
            WinUsb_ResetPipe(winusb, pipes.pipe_in);
            WinUsb_ResetPipe(winusb, pipes.pipe_out);
            let on: u8 = 1;
            WinUsb_SetPipePolicy(winusb, pipes.pipe_in, AUTO_CLEAR_STALL, 1, &on as *const u8 as *const _);
            Ok(pipes)
        }
    }

    /// How long a read may wait, or 0 to wait for as long as it takes.
    fn set_read_timeout(&self, ms: u32) -> io::Result<()> {
        let ok = unsafe {
            WinUsb_SetPipePolicy(
                self.winusb,
                self.pipe_in,
                PIPE_TRANSFER_TIMEOUT,
                size_of::<u32>() as u32,
                &ms as *const u32 as *const _,
            )
        };
        if ok == 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }

    pub fn read(&self, buffer: &mut [u8]) -> io::Result<usize> {
        let mut got = 0u32;
        let ok = unsafe {
            WinUsb_ReadPipe(self.winusb, self.pipe_in, buffer.as_mut_ptr(), buffer.len() as u32, &mut got, null_mut())
        };
        if ok == 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(got as usize)
    }

    pub fn write(&self, buffer: &[u8]) -> io::Result<()> {
        let mut sent = 0u32;
        let ok = unsafe {
            WinUsb_WritePipe(self.winusb, self.pipe_out, buffer.as_ptr(), buffer.len() as u32, &mut sent, null_mut())
        };
        if ok == 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }

    fn send(&self, command: u32, arg0: u32, arg1: u32, payload: &[u8]) -> io::Result<()> {
        let header = Header { command, arg0, arg1, data_length: payload.len() as u32 };
        // A header and its payload must stay together: another thread's message landing between
        // them corrupts the stream, and the tablet then waits forever.
        let _guard = self.send_lock.lock().unwrap();
        self.write(&header.encode())?;
        if !payload.is_empty() {
            self.write(payload)?;
        }
        Ok(())
    }
}

impl Drop for UsbPipes {
    fn drop(&mut self) {
        unsafe {
            WinUsb_Free(self.winusb);
            CloseHandle(self.device);
        }
    }
}

/// Reads one whole message, with a buffer big enough for any USB transfer it might receive.
fn read_message(pipes: &UsbPipes, buffer: &mut [u8]) -> io::Result<(Header, usize)> {
    let got = pipes.read(buffer)?;
    let header = Header::decode(&buffer[..got]).ok_or_else(|| io::Error::other("bad adb header"))?;
    let mut filled = 0;
    while filled < header.data_length as usize {
        filled += pipes.read(&mut buffer[filled..])?;
    }
    Ok((header, filled))
}

/// Signs the tablet's challenge with the key the tablet trusts.
pub fn sign_token(key: &PrivateKey, token: &[u8]) -> Result<Vec<u8>, String> {
    // adbd hands us the digest itself, so this signs it as-is, labelled as SHA-1.
    key.sign(Pkcs1v15Sign::new::<Sha1>(), token).map_err(|e| e.to_string())
}

/// Does the connect and authorize handshake, and returns the largest message the tablet takes. A
/// tablet that doesn't know this PC's key shows its "Allow USB debugging?" prompt, and while it
/// does, `waiting` is called every half second to say so and to ask whether to keep waiting.
pub fn handshake(pipes: &UsbPipes, key: &AdbKey, waiting: &mut dyn FnMut() -> bool) -> io::Result<u32> {
    let mut buffer = vec![0u8; READ_BUFFER];
    pipes.send(A_CNXN, A_VERSION, MAX_PAYLOAD, b"host::\0")?;
    let mut sent_signature = false;
    let mut offered: Option<Instant> = None;
    loop {
        match read_message(pipes, &mut buffer) {
            Ok((header, len)) => match header.command {
                A_CNXN => {
                    pipes.set_read_timeout(SETUP_TIMEOUT_MS)?;
                    return Ok(header.arg1.clamp(4096, MAX_PAYLOAD));
                }
                A_AUTH if header.arg0 == AUTH_TOKEN && !sent_signature => {
                    let signature = sign_token(&key.private, &buffer[..len]).map_err(io::Error::other)?;
                    pipes.send(A_AUTH, AUTH_SIGNATURE, 0, &signature)?;
                    sent_signature = true;
                }
                A_AUTH if header.arg0 == AUTH_TOKEN && offered.is_none() => {
                    // The tablet doesn't know this key, so offer it, which shows the Allow prompt.
                    let mut public = key.public_line.clone().into_bytes();
                    public.push(0);
                    pipes.send(A_AUTH, AUTH_RSAPUBLICKEY, 0, &public)?;
                    pipes.set_read_timeout(PROMPT_POLL_MS)?;
                    offered = Some(Instant::now());
                }
                _ => {}
            },
            Err(e) if e.raw_os_error() == Some(ERROR_SEM_TIMEOUT_CODE) && offered.is_some() => {
                if offered.is_some_and(|t| t.elapsed() >= PROMPT_LIMIT) || !waiting() {
                    return Err(io::Error::new(
                        io::ErrorKind::PermissionDenied,
                        "the tablet hasn't allowed this PC yet",
                    ));
                }
            }
            Err(e) => return Err(e),
        }
    }
}

/// Opens a stream to a service on the tablet, and returns the tablet's id for it.
pub fn open_stream(pipes: &UsbPipes, local_id: u32, service: &str, buffer: &mut [u8]) -> io::Result<u32> {
    let mut name = service.as_bytes().to_vec();
    name.push(0);
    pipes.send(A_OPEN, local_id, 0, &name)?;
    loop {
        let (header, _) = read_message(pipes, buffer)?;
        match header.command {
            A_OKAY if header.arg1 == local_id => return Ok(header.arg0),
            A_CLSE if header.arg1 == local_id => {
                return Err(io::Error::new(io::ErrorKind::ConnectionRefused, "the tablet refused the stream"))
            }
            A_WRTE => pipes.send(A_OKAY, header.arg1, header.arg0, &[])?,
            _ => {}
        }
    }
}

/// The tablet app's link, carried over this USB connection instead of by adb.exe's `adb reverse`.
struct AppStream {
    local: u32,
    remote: u32,
    tcp: TcpStream,
    can_send: Arc<AtomicBool>,
}

/// The live pen stream over direct USB. It also carries the tablet app's link, so the app doesn't
/// need to know which USB path is in use.
pub struct DirectLink {
    pipes: Arc<UsbPipes>,
    buffer: Vec<u8>,
    remote_pen: u32,
    pending: Vec<u8>,
    // Waiting for an acknowledgement here, instead of before returning a frame, keeps the USB
    // write from ever delaying SendInput.
    unacknowledged: bool,
    can_ping: Arc<AtomicBool>,
    closed: Arc<AtomicBool>,
    app_streams: Vec<AppStream>,
    next_app_stream: u32,
    app_port: u16,
    /// The largest message the tablet takes.
    max_payload: u32,
}

/// Sends pings from another thread.
pub struct DirectPinger {
    pipes: Arc<UsbPipes>,
    remote_pen: u32,
    can_ping: Arc<AtomicBool>,
    closed: Arc<AtomicBool>,
}

impl DirectPinger {
    /// Skips a ping while the last one is unanswered, because adb allows one unacknowledged write
    /// per stream. Fails once the link has closed, which ends the pinging thread.
    pub fn ping(&self, host_ns: u64) -> io::Result<()> {
        if self.closed.load(Ordering::Relaxed) {
            return Err(io::ErrorKind::NotConnected.into());
        }
        if self.can_ping.swap(false, Ordering::AcqRel) {
            self.pipes.send(A_WRTE, PEN_STREAM, self.remote_pen, &UpFrame::Ping { host_ns }.encode())?;
        }
        Ok(())
    }
}

/// adb.exe takes a moment to let go of the interface after it's stopped.
fn open_when_free() -> io::Result<UsbPipes> {
    let start = Instant::now();
    loop {
        match UsbPipes::open() {
            Ok(pipes) => return Ok(pipes),
            Err(_) if start.elapsed() < OPEN_RETRY => std::thread::sleep(Duration::from_millis(50)),
            Err(e) => return Err(e),
        }
    }
}

impl DirectLink {
    /// Connects, starts the helper, and waits for its hello.
    pub fn start(key: &AdbKey, helper_args: &str, app_port: u16) -> io::Result<(DirectLink, Hello)> {
        let pipes = Arc::new(open_when_free()?);
        Self::connected(pipes, app_port, key, &mut || false)?.start_helper(helper_args)
    }

    /// The same without adb.exe, which skips the seconds it takes to start. Anything the tablet is
    /// missing goes there over this connection first.
    pub fn start_quick(
        plan: &QuickStart,
        key: &AdbKey,
        waiting: &mut dyn FnMut() -> bool,
    ) -> Result<QuickStarted, QuickStartError> {
        let pipes = UsbPipes::open().map_err(|e| match e.raw_os_error() {
            Some(ERROR_ACCESS_DENIED_CODE | ERROR_SHARING_VIOLATION_CODE) => QuickStartError::Busy,
            _ => QuickStartError::Failed(e),
        })?;
        let mut link = Self::connected(Arc::new(pipes), plan.app_port, key, waiting)?;
        let installed = link.shell_output(STAMPS_STREAM, &crate::adb::read_stamps_command())?;
        let set_up = !crate::adb::stamps_match(&installed, plan.stamps);
        if set_up {
            link.set_up(plan).map_err(QuickStartError::SetupFailed)?;
        }
        let rotation = if plan.read_rotation { link.display_rotation() } else { None };
        if let Some(command) = plan.tablet_command {
            let mut service = format!("shell:{command}").into_bytes();
            service.push(0);
            link.pipes.send(A_OPEN, TABLET_COMMAND_STREAM, 0, &service)?;
        }
        let (link, hello) = link.start_helper(plan.helper_args)?;
        Ok(QuickStarted { link, hello, rotation, set_up })
    }

    /// Runs one command on the tablet without starting anything else, for when no session is open.
    pub fn run_once(key: &AdbKey, command: &str) -> io::Result<String> {
        let pipes = Arc::new(UsbPipes::open()?);
        let mut link = Self::connected(pipes, 0, key, &mut || false)?;
        link.shell_output(LAST_COMMAND_STREAM, command)
    }

    fn connected(
        pipes: Arc<UsbPipes>,
        app_port: u16,
        key: &AdbKey,
        waiting: &mut dyn FnMut() -> bool,
    ) -> io::Result<DirectLink> {
        pipes.set_read_timeout(SETUP_TIMEOUT_MS)?;
        let max_payload = handshake(&pipes, key, waiting)?;
        Ok(DirectLink {
            pipes,
            buffer: vec![0u8; READ_BUFFER],
            remote_pen: 0,
            pending: Vec::with_capacity(DOWN_FRAME_LEN * 8),
            unacknowledged: false,
            can_ping: Arc::new(AtomicBool::new(true)),
            closed: Arc::new(AtomicBool::new(false)),
            app_streams: Vec::new(),
            next_app_stream: FIRST_APP_STREAM,
            app_port,
            max_payload,
        })
    }

    /// Starts the helper. Any other copy is stopped first: after a drop, the old one can wait
    /// several seconds for this PC before it gives up, and it holds the socket until then.
    fn start_helper(mut self, helper_args: &str) -> io::Result<(DirectLink, Hello)> {
        let helper = crate::adb::REMOTE_HELPER;
        self.open(HELPER_STREAM, &format!("shell:pkill -x osutab-helper; exec {helper} {helper_args}"))?;
        let app_port = self.app_port;
        self.open(REVERSE_STREAM, &format!("reverse:forward:tcp:{app_port};tcp:{app_port}"))?;

        // The helper needs a moment before its socket exists.
        let start = Instant::now();
        self.remote_pen = loop {
            match self.open(PEN_STREAM, &format!("localabstract:{}", osutab_core::SOCKET_NAME)) {
                Ok(id) => break id,
                Err(e) if e.kind() == io::ErrorKind::ConnectionRefused && start.elapsed() < OPEN_RETRY => {
                    std::thread::sleep(Duration::from_millis(5));
                }
                Err(e) => return Err(e),
            }
        };

        let mut frame = [0u8; DOWN_FRAME_LEN];
        self.next_frame(&mut frame)?;
        let hello = match DownFrame::decode(&frame) {
            Some(DownFrame::Hello(h)) if h.version == PROTOCOL_VERSION => h,
            _ => return Err(io::Error::other("unexpected first frame from helper")),
        };
        self.pipes.set_read_timeout(0)?;
        Ok((self, hello))
    }

    /// Puts this build's helper and app on the tablet, then notes what's there.
    fn set_up(&mut self, plan: &QuickStart) -> io::Result<()> {
        let helper = crate::adb::REMOTE_HELPER;
        // Written beside the old one and moved over it, because a running program's file can't be
        // overwritten.
        let new_helper = format!("{helper}.new");
        self.push(&new_helper, 0o100755, &std::fs::read(plan.helper)?)?;
        self.shell_output(SETUP_STREAM, &format!("mv -f {new_helper} {helper} && chmod 755 {helper}"))?;
        if let Some(apk) = plan.app {
            self.push(TEMP_APK, 0o100644, &std::fs::read(apk)?)?;
            // -r keeps the app's data, and -d allows going back to an older build.
            let said =
                self.shell_output(SETUP_STREAM, &format!("pm install -r -d {TEMP_APK} 2>&1; rm -f {TEMP_APK}"))?;
            if !said.contains("Success") {
                return Err(io::Error::other(format!("installing the tablet app failed: {}", said.trim())));
            }
        }
        self.shell_output(SETUP_STREAM, &crate::adb::write_stamps_command(plan.stamps))?;
        Ok(())
    }

    /// Copies a file to the tablet with adb's file transfer protocol.
    fn push(&mut self, path: &str, mode: u32, data: &[u8]) -> io::Result<()> {
        let remote = self.open(SYNC_STREAM, "sync:")?;
        let spec = format!("{path},{mode}");
        let mut request = Vec::with_capacity(data.len() + data.len() / SYNC_DATA_MAX * 8 + 64);
        request.extend_from_slice(b"SEND");
        request.extend_from_slice(&(spec.len() as u32).to_le_bytes());
        request.extend_from_slice(spec.as_bytes());
        for chunk in data.chunks(SYNC_DATA_MAX) {
            request.extend_from_slice(b"DATA");
            request.extend_from_slice(&(chunk.len() as u32).to_le_bytes());
            request.extend_from_slice(chunk);
        }
        let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_secs() as u32);
        request.extend_from_slice(b"DONE");
        request.extend_from_slice(&now.to_le_bytes());
        let mut reply = Vec::new();
        self.write_stream(SYNC_STREAM, remote, &request, &mut reply)?;
        while reply.len() < 8 {
            self.read_stream(SYNC_STREAM, &mut reply)?;
        }
        let result = if &reply[..4] == b"OKAY" {
            Ok(())
        } else {
            let length = u32::from_le_bytes([reply[4], reply[5], reply[6], reply[7]]) as usize;
            while reply.len() < 8 + length {
                self.read_stream(SYNC_STREAM, &mut reply)?;
            }
            Err(io::Error::other(format!(
                "copying {path} to the tablet failed: {}",
                String::from_utf8_lossy(&reply[8..8 + length])
            )))
        };
        let _ = self.write_stream(SYNC_STREAM, remote, b"QUIT\0\0\0\0", &mut reply);
        let _ = self.pipes.send(A_CLSE, SYNC_STREAM, remote, &[]);
        result
    }

    /// Sends bytes on a stream, a message at a time, each waiting for the tablet's go-ahead. Anything
    /// the tablet sends on the same stream meanwhile goes into `reply`.
    fn write_stream(&mut self, local: u32, remote: u32, data: &[u8], reply: &mut Vec<u8>) -> io::Result<()> {
        for chunk in data.chunks(self.max_payload as usize) {
            self.pipes.send(A_WRTE, local, remote, chunk)?;
            loop {
                let (header, len) = read_message(&self.pipes, &mut self.buffer)?;
                match header.command {
                    A_OKAY if header.arg1 == local => break,
                    A_WRTE if header.arg1 == local => {
                        reply.extend_from_slice(&self.buffer[..len]);
                        self.pipes.send(A_OKAY, local, header.arg0, &[])?;
                    }
                    A_CLSE if header.arg1 == local => return Err(io::ErrorKind::UnexpectedEof.into()),
                    _ => self.handle_other(header, len)?,
                }
            }
        }
        Ok(())
    }

    /// Waits for the tablet's next message on a stream, and adds what it says to `into`.
    fn read_stream(&mut self, local: u32, into: &mut Vec<u8>) -> io::Result<()> {
        loop {
            let (header, len) = read_message(&self.pipes, &mut self.buffer)?;
            match header.command {
                A_WRTE if header.arg1 == local => {
                    into.extend_from_slice(&self.buffer[..len]);
                    return self.pipes.send(A_OKAY, local, header.arg0, &[]);
                }
                A_CLSE if header.arg1 == local => return Err(io::ErrorKind::UnexpectedEof.into()),
                _ => self.handle_other(header, len)?,
            }
        }
    }

    /// Which way the tablet's screen faces.
    fn display_rotation(&mut self) -> Option<Rotation> {
        let dump = self.shell_output(SETUP_STREAM, "dumpsys input | grep -m1 'Viewport INTERNAL'").ok()?;
        crate::adb::parse_rotation(&dump)
    }

    /// Runs a short command on the tablet and returns what it printed.
    fn shell_output(&mut self, local: u32, command: &str) -> io::Result<String> {
        self.open(local, &format!("shell:{command}"))?;
        let mut output = Vec::new();
        loop {
            let (header, len) = read_message(&self.pipes, &mut self.buffer)?;
            match header.command {
                A_WRTE if header.arg1 == local => {
                    output.extend_from_slice(&self.buffer[..len]);
                    self.pipes.send(A_OKAY, local, header.arg0, &[])?;
                }
                A_CLSE if header.arg1 == local => return Ok(String::from_utf8_lossy(&output).into_owned()),
                _ => self.handle_other(header, len)?,
            }
        }
    }

    pub fn is_usb3(&self) -> bool {
        self.pipes.usb3
    }

    /// For testing recovery: stops the helper on the tablet, as a crash there would.
    pub fn helper_stopper(&self) -> impl Fn() -> io::Result<()> + Send + 'static {
        let pipes = self.pipes.clone();
        move || {
            let mut service = b"shell:pkill -9 -x osutab-helper".to_vec();
            service.push(0);
            pipes.send(A_OPEN, STOP_HELPER_STREAM, 0, &service)
        }
    }

    pub fn pinger(&self) -> DirectPinger {
        DirectPinger {
            pipes: self.pipes.clone(),
            remote_pen: self.remote_pen,
            can_ping: self.can_ping.clone(),
            closed: self.closed.clone(),
        }
    }

    /// Opens a stream to a service on the tablet, and returns the tablet's id for it.
    fn open(&mut self, local: u32, service: &str) -> io::Result<u32> {
        let mut name = service.as_bytes().to_vec();
        name.push(0);
        self.pipes.send(A_OPEN, local, 0, &name)?;
        loop {
            let (header, len) = read_message(&self.pipes, &mut self.buffer)?;
            match header.command {
                A_OKAY if header.arg1 == local => return Ok(header.arg0),
                A_CLSE if header.arg1 == local => {
                    return Err(io::Error::new(
                        io::ErrorKind::ConnectionRefused,
                        format!("the tablet refused {service}"),
                    ))
                }
                _ => self.handle_other(header, len)?,
            }
        }
    }

    /// The next frame from the helper. Blocks until there is one.
    #[inline]
    pub fn next_frame(&mut self, frame: &mut [u8; DOWN_FRAME_LEN]) -> io::Result<()> {
        loop {
            if self.pending.len() >= DOWN_FRAME_LEN {
                frame.copy_from_slice(&self.pending[..DOWN_FRAME_LEN]);
                self.pending.drain(..DOWN_FRAME_LEN);
                return Ok(());
            }
            if self.unacknowledged {
                self.unacknowledged = false;
                self.pipes.send(A_OKAY, PEN_STREAM, self.remote_pen, &[])?;
            }
            let (header, len) = read_message(&self.pipes, &mut self.buffer)?;
            match header.command {
                A_WRTE if header.arg1 == PEN_STREAM => {
                    self.unacknowledged = true;
                    self.pending.extend_from_slice(&self.buffer[..len]);
                }
                A_OKAY if header.arg1 == PEN_STREAM => self.can_ping.store(true, Ordering::Release),
                A_CLSE if header.arg1 == PEN_STREAM => return Err(io::ErrorKind::UnexpectedEof.into()),
                _ => self.handle_other(header, len)?,
            }
        }
    }

    /// Everything that isn't pen data: the tablet app's link, and stream housekeeping.
    fn handle_other(&mut self, header: Header, len: usize) -> io::Result<()> {
        match header.command {
            A_OPEN => self.open_app_stream(header.arg0),
            A_WRTE => {
                self.pipes.send(A_OKAY, header.arg1, header.arg0, &[])?;
                if let Some(index) = self.app_streams.iter().position(|s| s.local == header.arg1) {
                    // A slow control link costs that link, not the pen.
                    if self.app_streams[index].tcp.write_all(&self.buffer[..len]).is_err() {
                        self.close_app_stream(index);
                    }
                }
                Ok(())
            }
            A_OKAY => {
                if let Some(stream) = self.app_streams.iter().find(|s| s.local == header.arg1) {
                    stream.can_send.store(true, Ordering::Release);
                }
                Ok(())
            }
            A_CLSE => {
                if let Some(index) = self.app_streams.iter().position(|s| s.local == header.arg1) {
                    self.app_streams.remove(index);
                }
                Ok(())
            }
            A_CNXN => Err(io::Error::new(io::ErrorKind::ConnectionReset, "the tablet restarted its USB connection")),
            _ => Ok(()),
        }
    }

    fn close_app_stream(&mut self, index: usize) {
        let stream = self.app_streams.remove(index);
        let _ = self.pipes.send(A_CLSE, stream.local, stream.remote, &[]);
    }

    /// The tablet app connected. Passes it to the local port it expects to reach.
    fn open_app_stream(&mut self, remote: u32) -> io::Result<()> {
        let local = self.next_app_stream;
        self.next_app_stream += 1;
        let tcp = match TcpStream::connect((Ipv4Addr::LOCALHOST, self.app_port)) {
            Ok(tcp) => tcp,
            Err(_) => return self.pipes.send(A_CLSE, 0, remote, &[]),
        };
        let _ = tcp.set_nodelay(true);
        let _ = tcp.set_write_timeout(Some(APP_WRITE_TIMEOUT));
        let mut reader = tcp.try_clone()?;
        let can_send = Arc::new(AtomicBool::new(true));
        self.pipes.send(A_OKAY, local, remote, &[])?;
        self.app_streams.push(AppStream { local, remote, tcp, can_send: can_send.clone() });

        let (pipes, closed) = (self.pipes.clone(), self.closed.clone());
        std::thread::spawn(move || {
            crate::tuning::raise_this_thread();
            let mut chunk = [0u8; 4096];
            while let Ok(n) = reader.read(&mut chunk) {
                if n == 0 {
                    break;
                }
                while !can_send.swap(false, Ordering::AcqRel) {
                    if closed.load(Ordering::Relaxed) {
                        return;
                    }
                    std::thread::sleep(Duration::from_millis(1));
                }
                if pipes.send(A_WRTE, local, remote, &chunk[..n]).is_err() {
                    return;
                }
            }
            let _ = pipes.send(A_CLSE, local, remote, &[]);
        });
        Ok(())
    }

    /// Runs one last command on the tablet before closing, and waits for it to finish.
    pub fn run_before_closing(&mut self, command: &str) -> io::Result<()> {
        self.pipes.set_read_timeout(LAST_COMMAND_TIMEOUT_MS)?;
        self.shell_output(LAST_COMMAND_STREAM, command).map(|_| ())
    }

    /// Says goodbye, so the helper exits and Android gets the pen back straight away.
    pub fn close(&mut self) {
        self.closed.store(true, Ordering::Relaxed);
        for stream in self.app_streams.drain(..) {
            let _ = stream.tcp.shutdown(std::net::Shutdown::Both);
            let _ = self.pipes.send(A_CLSE, stream.local, stream.remote, &[]);
        }
        let _ = self.pipes.send(A_CLSE, PEN_STREAM, self.remote_pen, &[]);
    }
}

impl Drop for DirectLink {
    fn drop(&mut self) {
        self.closed.store(true, Ordering::Relaxed);
        for stream in self.app_streams.drain(..) {
            let _ = stream.tcp.shutdown(std::net::Shutdown::Both);
        }
    }
}

/// Measures round trips through the helper over this direct path, to compare with `--ping-bench`.
pub fn bench(seconds: u64) -> io::Result<()> {
    const PERIOD: Duration = Duration::from_micros(2080);

    let pipes = Arc::new(UsbPipes::open()?);
    let key = crate::adbkey::load_or_create(
        &crate::adbkey::key_dir().ok_or_else(|| io::Error::other("no user profile folder"))?,
    )?;
    handshake(&pipes, &key, &mut || false)?;
    println!("connected to the tablet directly over USB");
    let mut buffer = vec![0u8; READ_BUFFER];
    open_stream(
        &pipes,
        HELPER_STREAM,
        "shell:pkill -x osutab-helper; exec /data/local/tmp/osutab-helper --no-grab",
        &mut buffer,
    )?;

    let start_wait = Instant::now();
    let remote = loop {
        match open_stream(&pipes, PEN_STREAM, &format!("localabstract:{}", osutab_core::SOCKET_NAME), &mut buffer) {
            Ok(id) => break id,
            Err(e) if e.kind() == io::ErrorKind::ConnectionRefused && start_wait.elapsed() < Duration::from_secs(3) => {
                std::thread::sleep(Duration::from_millis(30));
            }
            Err(e) => return Err(e),
        }
    };
    println!("pen stream open");

    let clock = Instant::now();
    let credit = Arc::new(AtomicU32::new(1));
    let stop = Arc::new(AtomicBool::new(false));
    let writer = {
        let (pipes, credit, stop) = (pipes.clone(), credit.clone(), stop.clone());
        std::thread::spawn(move || -> io::Result<()> {
            let mut next = Instant::now();
            while !stop.load(Ordering::Relaxed) {
                next += PERIOD;
                while Instant::now() < next {
                    std::hint::spin_loop();
                }
                // adb allows one unacknowledged write per stream.
                if credit.swap(0, Ordering::AcqRel) == 0 {
                    continue;
                }
                let host_ns = clock.elapsed().as_nanos() as u64;
                pipes.send(A_WRTE, PEN_STREAM, remote, &UpFrame::Ping { host_ns }.encode())?;
            }
            Ok(())
        })
    };

    let mut times = Vec::new();
    let mut pending: Vec<u8> = Vec::new();
    let end = Instant::now() + Duration::from_secs(seconds);
    while Instant::now() < end {
        let (header, len) = read_message(&pipes, &mut buffer)?;
        let received = clock.elapsed().as_nanos() as u64;
        match header.command {
            A_OKAY if header.arg1 == PEN_STREAM => credit.store(1, Ordering::Release),
            A_WRTE => {
                pipes.send(A_OKAY, header.arg1, header.arg0, &[])?;
                if header.arg1 == PEN_STREAM {
                    pending.extend_from_slice(&buffer[..len]);
                    while pending.len() >= DOWN_FRAME_LEN {
                        let frame: [u8; DOWN_FRAME_LEN] = pending[..DOWN_FRAME_LEN].try_into().unwrap();
                        pending.drain(..DOWN_FRAME_LEN);
                        if let Some(DownFrame::Pong(p)) = DownFrame::decode(&frame) {
                            times.push(received.saturating_sub(p.echo_ns) as f32 / 1e6);
                        }
                    }
                }
            }
            A_CLSE if header.arg1 == PEN_STREAM => return Err(io::Error::other("the tablet closed the pen stream")),
            _ => {}
        }
    }
    stop.store(true, Ordering::Relaxed);
    // Not joined: a write in flight can wait on a reply nobody is reading now. Exiting ends it.
    drop(writer);
    let d = crate::stats::Dist::of(&mut times);
    println!(
        "round trip ms: p50 {:.3} p90 {:.3} p99 {:.3} p99.9 {:.3} max {:.3} (n={})",
        d.p50, d.p90, d.p99, d.p999, d.max, d.count
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn header_round_trip() {
        let h = Header { command: A_WRTE, arg0: 7, arg1: 9, data_length: 32 };
        assert_eq!(Header::decode(&h.encode()), Some(h));
    }

    #[test]
    fn known_cnxn_bytes() {
        // Checked against adb's own protocol description: "CNXN", then fields, then the magic.
        let b = Header { command: A_CNXN, arg0: A_VERSION, arg1: MAX_PAYLOAD, data_length: 7 }.encode();
        assert_eq!(&b[0..4], b"CNXN");
        assert_eq!(&b[4..8], &[0x01, 0x00, 0x00, 0x01]);
        assert_eq!(&b[12..16], &[7, 0, 0, 0]);
        assert_eq!(&b[20..24], &[0xbc, 0xb1, 0xa7, 0xb1]);
    }

    #[test]
    fn bad_headers_are_rejected() {
        assert_eq!(Header::decode(&[0u8; 10]), None);
        let mut b = Header { command: A_OKAY, arg0: 1, arg1: 2, data_length: 0 }.encode();
        b[20] ^= 1;
        assert_eq!(Header::decode(&b), None);
    }

    /// What adbd checks: a 256-byte signature over the token itself, labelled as a SHA-1 digest.
    #[test]
    fn a_token_is_signed_the_way_adbd_checks_it() {
        const SHA1_LABEL: [u8; 15] =
            [0x30, 0x21, 0x30, 0x09, 0x06, 0x05, 0x2b, 0x0e, 0x03, 0x02, 0x1a, 0x05, 0, 0x04, 0x14];
        let key = PrivateKey::new(&mut getrandom::SysRng, 2048).unwrap();
        let token: [u8; 20] = std::array::from_fn(|i| i as u8);
        let signature = sign_token(&key, &token).unwrap();
        assert_eq!(signature.len(), 256);
        let labelled = [&SHA1_LABEL[..], &token].concat();
        key.as_public_key().verify(Pkcs1v15Sign::new_unprefixed(), &labelled, &signature).unwrap();
        assert!(sign_token(&key, &token[..19]).is_err());
    }

    #[test]
    fn recognises_this_tablets_real_interface_path() {
        // With Samsung's driver, as on the test PC.
        let real = r"\\?\usb#vid_04e8&pid_6860&adb#7&3073af68&0&0003#{dee824ef-729b-4a0e-9c14-b7117d33a817}";
        assert!(is_adb_interface(real, false));
        let camera = r"\\?\usb#vid_174f&pid_246f&mi_02#7&2c27ee68&1&0002#{dee824ef-729b-4a0e-9c14-b7117d33a817}";
        assert!(!is_adb_interface(camera, false));
        // Without it, Windows' own driver names the interface by its number. Only the Android device
        // interface list says it's the ADB one.
        let generic = r"\\?\usb#vid_04e8&pid_6860&mi_02#7&3073af68&0&0002#{f72fe0d4-cbcb-407d-8814-9ed673d0dd6b}";
        assert!(is_adb_interface(generic, true));
        assert!(!is_adb_interface(generic, false), "a Samsung interface in the general list could be anything");
        let other_phone = r"\\?\usb#vid_18d1&pid_4ee7&mi_01#7&1a2b3c4d&0&0001#{f72fe0d4-cbcb-407d-8814-9ed673d0dd6b}";
        assert!(!is_adb_interface(other_phone, true));
    }
}
