use onyx_kvm_hid_broker::{MAX_FRAME_LEN, ReportBytes, decode_and_authorize};
use std::env;
use std::fs::{self, File, OpenOptions, Permissions};
use std::io::{self, Read, Write};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::time::Duration;

const CONTROL_IDLE_TIMEOUT: Duration = Duration::from_secs(30);
const DEFAULT_SOCKET: &str = "/run/onyx-kvm/hid.sock";
const DEFAULT_ENABLE: &str = "/run/onyx-kvm/hid-enabled";
const DEFAULT_KEYBOARD: &str = "/dev/hidg0";
const DEFAULT_POINTER: &str = "/dev/hidg1";
#[cfg(target_os = "linux")]
const ONYX_KVM_UID: u32 = 900;
const ONYX_KVM_GID: u32 = 900;

struct Config {
    socket: PathBuf,
    enable: PathBuf,
    keyboard: PathBuf,
    pointer: PathBuf,
}

fn main() -> ExitCode {
    let config = Config {
        socket: env_path("ONYX_KVM_HID_SOCKET", DEFAULT_SOCKET),
        enable: env_path("ONYX_KVM_HID_ENABLE", DEFAULT_ENABLE),
        keyboard: env_path("ONYX_KVM_HID_KEYBOARD", DEFAULT_KEYBOARD),
        pointer: env_path("ONYX_KVM_HID_POINTER", DEFAULT_POINTER),
    };
    match run(&config) {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("onyx-kvm-hid-broker: {error}");
            ExitCode::FAILURE
        }
    }
}

fn env_path(name: &str, default: &str) -> PathBuf {
    env::var_os(name).map_or_else(|| PathBuf::from(default), PathBuf::from)
}

fn run(config: &Config) -> io::Result<()> {
    if let Some(parent) = config.socket.parent() {
        fs::create_dir_all(parent)?;
        fs::set_permissions(parent, Permissions::from_mode(0o2770))?;
    }
    match fs::remove_file(&config.socket) {
        Ok(()) => {}
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => return Err(error),
    }
    let listener = UnixListener::bind(&config.socket)?;
    rustix::fs::chown(
        &config.socket,
        Some(rustix::fs::Uid::from_raw(0)),
        Some(rustix::fs::Gid::from_raw(ONYX_KVM_GID)),
    )
    .map_err(io::Error::from)?;
    fs::set_permissions(&config.socket, Permissions::from_mode(0o660))?;
    for connection in listener.incoming() {
        match connection {
            Ok(stream) => {
                if let Err(error) = serve(stream, config) {
                    eprintln!("onyx-kvm-hid-broker: client rejected: {error}");
                }
            }
            Err(error) => eprintln!("onyx-kvm-hid-broker: accept failed: {error}"),
        }
    }
    Ok(())
}

fn serve(stream: UnixStream, config: &Config) -> io::Result<()> {
    authenticate_peer(&stream)?;
    stream.set_read_timeout(Some(CONTROL_IDLE_TIMEOUT))?;
    stream.set_write_timeout(Some(CONTROL_IDLE_TIMEOUT))?;
    let keyboard = open_device(&config.keyboard)?;
    let pointer = open_device(&config.pointer)?;
    serve_reports(stream, &config.enable, keyboard, pointer)
}

fn serve_reports(
    mut stream: UnixStream,
    enable: &Path,
    mut keyboard: impl Write,
    mut pointer: impl Write,
) -> io::Result<()> {
    let result = serve_frames(&mut stream, enable, &mut keyboard, &mut pointer);
    let keyboard_release = keyboard.write_all(&[0_u8; 8]);
    let pointer_release = pointer.write_all(&[0_u8; 4]);
    result.and(keyboard_release).and(pointer_release)
}

#[cfg(target_os = "linux")]
fn authenticate_peer(stream: &UnixStream) -> io::Result<()> {
    let credentials = rustix::net::sockopt::socket_peercred(stream).map_err(io::Error::from)?;
    if credentials.uid.as_raw() != ONYX_KVM_UID {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            format!("peer uid {} is not authorized", credentials.uid.as_raw()),
        ));
    }
    Ok(())
}

#[cfg(not(target_os = "linux"))]
fn authenticate_peer(_stream: &UnixStream) -> io::Result<()> {
    Err(io::Error::new(
        io::ErrorKind::Unsupported,
        "peer credential authentication requires Linux",
    ))
}

fn open_device(path: &Path) -> io::Result<File> {
    OpenOptions::new().write(true).open(path)
}

fn serve_frames(
    stream: &mut UnixStream,
    enable: &Path,
    keyboard: &mut impl Write,
    pointer: &mut impl Write,
) -> io::Result<()> {
    loop {
        let mut header = [0_u8; 5];
        match stream.read_exact(&mut header) {
            Ok(()) => {}
            Err(error)
                if matches!(
                    error.kind(),
                    io::ErrorKind::UnexpectedEof
                        | io::ErrorKind::WouldBlock
                        | io::ErrorKind::TimedOut
                ) =>
            {
                return Ok(());
            }
            Err(error) => return Err(error),
        }
        let payload_len = usize::from(header[4]);
        if payload_len > MAX_FRAME_LEN - header.len() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "oversized HID frame",
            ));
        }
        let mut frame = [0_u8; MAX_FRAME_LEN];
        frame[..header.len()].copy_from_slice(&header);
        stream.read_exact(&mut frame[header.len()..header.len() + payload_len])?;
        let enabled = enable.is_file();
        let report = decode_and_authorize(&frame[..header.len() + payload_len], enabled)
            .map_err(|error| io::Error::new(io::ErrorKind::PermissionDenied, error.to_string()))?;
        match report.bytes() {
            ReportBytes::Keyboard(bytes) => keyboard.write_all(&bytes)?,
            ReportBytes::Pointer(bytes) => pointer.write_all(&bytes)?,
        }
        stream.write_all(&[0])?;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn releases_held_inputs_on_disconnect_without_releasing_between_reports() -> io::Result<()> {
        check_held_input_cleanup(None)
    }

    #[test]
    fn releases_held_inputs_when_the_client_goes_idle() -> io::Result<()> {
        check_held_input_cleanup(Some(Duration::from_secs(1)))
    }

    fn check_held_input_cleanup(idle_timeout: Option<Duration>) -> io::Result<()> {
        let (mut client, broker) = UnixStream::pair()?;
        client.set_read_timeout(Some(Duration::from_secs(2)))?;
        broker.set_read_timeout(idle_timeout)?;
        let worker = std::thread::spawn(move || {
            let mut keyboard = Vec::new();
            let mut pointer = Vec::new();
            let enable = Path::new(concat!(env!("CARGO_MANIFEST_DIR"), "/Cargo.toml"));
            serve_reports(broker, enable, &mut keyboard, &mut pointer)?;
            Ok::<_, io::Error>((keyboard, pointer))
        });

        let key_down = [0, 0, 4, 0, 0, 0, 0, 0];
        let key_up = [0; 8];
        let drag = [1, 5, 0, 0];
        for (kind, payload) in [
            (1, key_down.as_slice()),
            (2, drag.as_slice()),
            (1, key_up.as_slice()),
            (1, key_down.as_slice()),
        ] {
            let len = u8::try_from(payload.len()).map_err(io::Error::other)?;
            client.write_all(&[b'C', b'K', 1, kind, len])?;
            client.write_all(payload)?;
            let mut ack = [1];
            client.read_exact(&mut ack)?;
            assert_eq!(ack, [0]);
        }
        if idle_timeout.is_none() {
            drop(client);
        }

        let (keyboard, pointer) = worker
            .join()
            .map_err(|_| io::Error::other("broker thread panicked"))??;
        assert_eq!(keyboard, [key_down, key_up, key_down, key_up].concat());
        assert_eq!(pointer, [drag, [0; 4]].concat());
        Ok(())
    }
}
