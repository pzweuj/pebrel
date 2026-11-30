use std::path::Path;
use std::process::{Command, Stdio};

use super::Platform;

pub fn open(path: &Path) -> std::io::Result<()> {
    #[cfg(windows)]
    {
        return windows_shell_open(path, 0);
    }
    #[cfg(not(windows))]
    {
        let res = open_command(Platform::current(), path).spawn().map(|_| ());
        #[cfg(target_os = "linux")]
        if res.is_err() {
            if command("gio").arg("open").arg(path).spawn().is_ok() {
                return Ok(());
            }
        }
        res
    }
}

/// Launch a managed copy on a worker and return its owner after the OS handoff.
/// File association handlers can run a nested Windows message loop.
#[cfg(feature = "gpui-shell")]
pub(crate) async fn open_owned<T: AsRef<Path> + Send + 'static>(file: T) -> std::io::Result<T> {
    #[cfg(windows)]
    let launch =
        |path: &Path| windows_shell_open(path, windows_sys::Win32::UI::Shell::SEE_MASK_NOASYNC);
    #[cfg(not(windows))]
    let launch = open;
    open_owned_with(file, launch).await
}

#[cfg(feature = "gpui-shell")]
async fn open_owned_with<T: AsRef<Path> + Send + 'static>(
    file: T,
    launch: impl FnOnce(&Path) -> std::io::Result<()> + Send + 'static,
) -> std::io::Result<T> {
    let (tx, rx) = futures::channel::oneshot::channel();
    std::thread::Builder::new().name("file-association".into()).spawn(move || {
        let result = (|| {
            #[cfg(windows)]
            let _apartment = ShellApartment::new()?;
            launch(file.as_ref())?;
            Ok(file)
        })();
        let _ = tx.send(result);
    })?;
    rx.await.map_err(std::io::Error::other)?
}

#[cfg(all(windows, feature = "gpui-shell"))]
struct ShellApartment;

#[cfg(all(windows, feature = "gpui-shell"))]
impl ShellApartment {
    fn new() -> std::io::Result<Self> {
        use windows_sys::Win32::System::Com::{
            COINIT_APARTMENTTHREADED, COINIT_DISABLE_OLE1DDE, CoInitializeEx,
        };
        let result = unsafe {
            CoInitializeEx(
                std::ptr::null(),
                (COINIT_APARTMENTTHREADED | COINIT_DISABLE_OLE1DDE) as u32,
            )
        };
        if result < 0 {
            return Err(std::io::Error::other(format!(
                "COM initialization failed (HRESULT {result:#010x})"
            )));
        }
        Ok(Self)
    }
}

#[cfg(all(windows, feature = "gpui-shell"))]
impl Drop for ShellApartment {
    fn drop(&mut self) {
        unsafe { windows_sys::Win32::System::Com::CoUninitialize() };
    }
}

/// Open through the Windows shell association. On a short-lived STA worker,
/// SEE_MASK_NOASYNC completes the launch handshake before its apartment exits.
#[cfg(windows)]
fn windows_shell_open(path: &Path, flags: u32) -> std::io::Result<()> {
    use std::os::windows::ffi::OsStrExt as _;
    use windows_sys::Win32::Foundation::ERROR_NO_ASSOCIATION;
    use windows_sys::Win32::UI::Shell::{SEE_MASK_FLAG_NO_UI, SHELLEXECUTEINFOW, ShellExecuteExW};
    use windows_sys::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL;

    fn wide(value: &std::ffi::OsStr) -> Vec<u16> {
        value.encode_wide().chain(std::iter::once(0)).collect()
    }

    let file = wide(path.as_os_str());
    let directory =
        path.parent().filter(|parent| !parent.as_os_str().is_empty()).map(|p| wide(p.as_os_str()));
    let execute = |verb: &str| {
        let verb = wide(verb.as_ref());
        let mut info: SHELLEXECUTEINFOW = unsafe { std::mem::zeroed() };
        info.cbSize = std::mem::size_of_val(&info) as u32;
        info.fMask = flags | SEE_MASK_FLAG_NO_UI;
        info.lpVerb = verb.as_ptr();
        info.lpFile = file.as_ptr();
        info.lpDirectory = directory.as_ref().map_or(std::ptr::null(), |dir| dir.as_ptr());
        info.nShow = SW_SHOWNORMAL;
        if unsafe { ShellExecuteExW(&mut info) } == 0 {
            Err(std::io::Error::last_os_error())
        } else {
            Ok(())
        }
    };
    match execute("open") {
        Err(error) if error.raw_os_error() == Some(ERROR_NO_ASSOCIATION as i32) => {
            execute("openas").or_else(|_| open_command(Platform::Windows, path).spawn().map(|_| ()))
        },
        result => result,
    }
}

pub fn reveal(path: &Path) -> std::io::Result<()> {
    match reveal_command(Platform::current(), path) {
        Some(mut command) => command.spawn().map(|_| ()),
        None => Ok(()),
    }
}

fn command(program: &str) -> Command {
    let mut command = Command::new(program);
    command.stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null());
    command
}

fn open_command(platform: Platform, path: &Path) -> Command {
    let program = match platform {
        Platform::Windows => "explorer.exe",
        Platform::MacOS => "open",
        Platform::Linux => "xdg-open",
    };
    let mut command = command(program);
    command.arg(path);
    command
}

fn reveal_command(platform: Platform, path: &Path) -> Option<Command> {
    let mut command = match platform {
        Platform::Windows => return Some(windows_reveal_command(path)),
        Platform::MacOS => command("open"),
        Platform::Linux => return path.parent().map(|parent| open_command(platform, parent)),
    };
    command.arg("-R").arg(path);
    Some(command)
}

/// explorer 自己解析命令行，不遵守 CommandLineToArgvW：`/select,<path>` 整体被
/// 标准 quoting 包成 `"/select,<path>"` 后，它会在路径的第一个空格处截断，
/// 目标不存在就回退到仍然存在的祖先目录（实测 `D:\…\My Projects\…\file`
/// 打开了 `D:\Documents`）。引号必须只包住路径，即 `/select,"<path>"`，
/// 所以用 `raw_arg` 跳过标准 quoting。Windows 路径本身不能含 `"`，拼接安全。
#[cfg(windows)]
fn windows_reveal_command(path: &Path) -> Command {
    use std::os::windows::process::CommandExt;
    let mut command = command("explorer.exe");
    command.raw_arg(windows_select_arg(path));
    command
}

/// 非 Windows 构建只用于跨平台测试：让 argv 内容与 Windows 上 `raw_arg`
/// 写入的原始串完全一致，测试因此不需要按平台分叉。
#[cfg(not(windows))]
fn windows_reveal_command(path: &Path) -> Command {
    let mut command = command("explorer.exe");
    command.arg(windows_select_arg(path));
    command
}

fn windows_select_arg(path: &Path) -> std::ffi::OsString {
    let mut select = std::ffi::OsString::from("/select,\"");
    select.push(path.as_os_str());
    select.push(std::ffi::OsStr::new("\""));
    select
}

#[cfg(test)]
mod tests {
    use std::ffi::OsString;

    use super::*;

    #[cfg(feature = "gpui-shell")]
    #[test]
    fn external_edit_launch_can_wait_while_the_caller_keeps_running() {
        use futures::FutureExt as _;
        use std::sync::mpsc;
        use std::time::Duration;

        let caller = std::thread::current().id();
        let (release, wait) = mpsc::channel();
        let path = std::path::PathBuf::from("edited file.txt");
        let mut pending = Box::pin(open_owned_with(path.clone(), move |_| {
            assert_ne!(caller, std::thread::current().id());
            wait.recv_timeout(Duration::from_secs(5)).map_err(std::io::Error::other)
        }));
        assert!(pending.as_mut().now_or_never().is_none());
        release.send(()).unwrap();
        assert_eq!(futures::executor::block_on(pending).unwrap(), path);
    }

    #[cfg(all(windows, feature = "gpui-shell"))]
    #[test]
    fn external_edit_shell_reports_a_missing_file() {
        let dir = tempfile::tempdir().unwrap();
        let error =
            futures::executor::block_on(open_owned(dir.path().join("missing.txt"))).unwrap_err();
        assert_eq!(error.kind(), std::io::ErrorKind::NotFound);
    }

    #[test]
    fn open_keeps_the_path_as_one_argument_on_every_platform() {
        let path = Path::new("project with spaces").join("file.txt");
        for (platform, program) in [
            (Platform::Windows, "explorer.exe"),
            (Platform::MacOS, "open"),
            (Platform::Linux, "xdg-open"),
        ] {
            let command = open_command(platform, &path);
            assert_eq!(command.get_program(), program);
            assert_eq!(command.get_args().collect::<Vec<_>>(), [path.as_os_str()]);
        }
    }

    #[test]
    fn reveal_preserves_platform_selection_semantics() {
        let path = Path::new("project with spaces").join("file.txt");
        for (platform, program, arguments) in [
            (Platform::Windows, "explorer.exe", vec![windows_select_arg(&path)]),
            (Platform::MacOS, "open", vec![OsString::from("-R"), path.clone().into_os_string()]),
            (Platform::Linux, "xdg-open", vec![path.parent().unwrap().as_os_str().to_owned()]),
        ] {
            let command = reveal_command(platform, &path).unwrap();
            assert_eq!(command.get_program(), program);
            assert_eq!(command.get_args().collect::<Vec<_>>(), arguments);
        }
        assert!(reveal_command(Platform::Linux, Path::new("")).is_none());
    }

    #[test]
    fn windows_reveal_quotes_only_the_path_after_the_select_switch() {
        let arg = windows_select_arg(Path::new("D:\\Documents\\HTA\\My Projects\\file.txt"));
        assert_eq!(arg, OsString::from("/select,\"D:\\Documents\\HTA\\My Projects\\file.txt\""));
    }
}
