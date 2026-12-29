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
