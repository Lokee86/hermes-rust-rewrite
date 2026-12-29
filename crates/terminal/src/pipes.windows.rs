// Even with null stdio, a long-lived gateway can inherit the original
// redirected handles and prevent the calling shell from ever observing EOF.
pub(super) fn isolate_pipes() -> std::io::Result<()> {
    use std::io::{stderr, stdin, stdout};
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::Foundation::{HANDLE_FLAG_INHERIT, SetHandleInformation};
    use windows_sys::Win32::Storage::FileSystem::{FILE_TYPE_PIPE, GetFileType};

    for handle in [
        stdin().as_raw_handle(),
        stdout().as_raw_handle(),
        stderr().as_raw_handle(),
    ] {
        // SAFETY: these are borrowed standard handles. Only change inheritance
        // for pipes, without closing handles or touching console modes.
        unsafe {
            if GetFileType(handle) == FILE_TYPE_PIPE
                && SetHandleInformation(handle, HANDLE_FLAG_INHERIT, 0) == 0
            {
                return Err(std::io::Error::last_os_error());
            }
        }
    }
    Ok(())
}

#[test]
fn redirected_handles_are_private() -> std::io::Result<()> {
    use std::io::{stderr, stdin, stdout};
    use std::os::windows::io::AsRawHandle;
    use std::process::{Command, Stdio};
    use windows_sys::Win32::Foundation::{
        GetHandleInformation, HANDLE_FLAG_INHERIT, SetHandleInformation,
    };
    use windows_sys::Win32::Storage::FileSystem::{FILE_TYPE_PIPE, GetFileType};

    // Work in a short-lived test process. Changing the test runner's own
    // handles would race other tests, and waiting for a gateway to exit can
    // hang indefinitely when it inherits a pipe.
    const CHILD: &str = "MERCURY_TEST_REDIRECTED_HANDLES";
    if std::env::var_os(CHILD).is_none() {
        let output = Command::new(std::env::current_exe()?)
            .args([
                "--exact",
                "pipes::redirected_handles_are_private",
                "--nocapture",
            ])
            .env(CHILD, "1")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .output()?;
        assert!(output.status.success(), "{output:?}");
        assert!(String::from_utf8_lossy(&output.stdout).contains("checked three pipes"));
        return Ok(());
    }

    let handles = [
        stdin().as_raw_handle(),
        stdout().as_raw_handle(),
        stderr().as_raw_handle(),
    ];
    for handle in handles {
        // SAFETY: the child owns these open standard handles for the whole test.
        unsafe {
            assert_eq!(GetFileType(handle), FILE_TYPE_PIPE);
            assert_ne!(
                SetHandleInformation(handle, HANDLE_FLAG_INHERIT, HANDLE_FLAG_INHERIT),
                0
            );
        }
    }
    isolate_pipes()?;
    for handle in handles {
        let mut flags = 0;
        // SAFETY: the handle is still borrowed and flags is writable.
        assert_ne!(unsafe { GetHandleInformation(handle, &mut flags) }, 0);
        assert_eq!(flags & HANDLE_FLAG_INHERIT, 0);
    }
    println!("checked three pipes");
    Ok(())
}
