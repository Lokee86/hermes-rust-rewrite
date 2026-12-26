//! Private history files, including the temporary file before its first byte.
//! Inspect the opened object, never a second lookup of its path.
use std::{
    fs::{File, OpenOptions},
    io::{self, ErrorKind},
    os::windows::{
        ffi::OsStrExt,
        fs::OpenOptionsExt,
        io::{AsRawHandle, FromRawHandle, OwnedHandle},
    },
    path::Path,
    ptr,
};
use windows_sys::Win32::{
    Foundation::{GENERIC_READ, GENERIC_WRITE, INVALID_HANDLE_VALUE, LocalFree},
    Security::{
        ACL, ACL_REVISION, ACL_SIZE_INFORMATION, AclSizeInformation, AddAccessAllowedAce,
        Authorization::{GetSecurityInfo, SE_FILE_OBJECT, SetSecurityInfo},
        DACL_SECURITY_INFORMATION, EqualSid, GetAclInformation, GetSecurityDescriptorControl,
        GetTokenInformation, InitializeAcl, InitializeSecurityDescriptor, IsValidAcl,
        OWNER_SECURITY_INFORMATION, PROTECTED_DACL_SECURITY_INFORMATION, PSID, SE_DACL_PROTECTED,
        SECURITY_ATTRIBUTES, SECURITY_DESCRIPTOR, SECURITY_MAX_SID_SIZE,
        SetSecurityDescriptorControl, SetSecurityDescriptorDacl, SetSecurityDescriptorOwner,
        TOKEN_QUERY, TOKEN_USER, TokenUser,
    },
    Storage::FileSystem::{
        BY_HANDLE_FILE_INFORMATION, CREATE_NEW, CreateFileW, FILE_ALL_ACCESS,
        FILE_ATTRIBUTE_NORMAL, FILE_ATTRIBUTE_REPARSE_POINT, FILE_FLAG_OPEN_REPARSE_POINT,
        FILE_SHARE_DELETE, FILE_SHARE_READ, FILE_SHARE_WRITE, GetFileInformationByHandle,
        WRITE_DAC,
    },
    System::{
        SystemServices::SECURITY_DESCRIPTOR_REVISION,
        Threading::{GetCurrentProcess, OpenProcessToken},
    },
};

// Win32 flags form a union, including when masks share bits.
fn flags(values: &[u32]) -> u32 {
    values.iter().fold(0, |mask, value| mask | value)
}

fn check(ok: i32) -> io::Result<()> {
    if ok == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

fn status(code: u32) -> io::Result<()> {
    if code != 0 {
        return Err(io::Error::from_raw_os_error(code as i32));
    }
    Ok(())
}

// TOKEN_USER points into its own trailing buffer. Keep that allocation fixed
// for both the owner comparison and construction of the single allow entry.
#[repr(C)]
#[derive(Default)]
struct User {
    token: TOKEN_USER,
    sid: [u32; SECURITY_MAX_SID_SIZE as usize / 4],
}

impl User {
    fn current() -> io::Result<Box<Self>> {
        let mut user = Box::<Self>::default();
        let mut token = ptr::null_mut();
        let mut bytes = 0;
        // SAFETY: the process pseudo handle is borrowed. The returned handle
        // is owned and the aligned buffer holds TOKEN_USER plus any valid SID.
        unsafe {
            check(OpenProcessToken(
                GetCurrentProcess(),
                TOKEN_QUERY,
                &mut token,
            ))?;
            let token = OwnedHandle::from_raw_handle(token);
            check(GetTokenInformation(
                token.as_raw_handle(),
                TokenUser,
                ptr::from_mut(&mut *user).cast(),
                size_of::<Self>() as u32,
                &mut bytes,
            ))?;
        }
        Ok(user)
    }

    fn sid(&self) -> PSID {
        self.token.User.Sid
    }

    fn acl(&self) -> io::Result<Box<[u32; 32]>> {
        // 128 aligned bytes hold the ACL header, one allow ACE and a maximum SID.
        let mut buf = Box::new([0u32; 32]);
        let acl = buf.as_mut_ptr().cast();
        // SAFETY: the ACL API copies the SID into the checked buffer.
        unsafe {
            check(InitializeAcl(acl, size_of_val(&*buf) as u32, ACL_REVISION))?;
            check(AddAccessAllowedAce(
                acl,
                ACL_REVISION,
                FILE_ALL_ACCESS,
                self.sid(),
            ))?;
        }
        Ok(buf)
    }
}

pub(super) fn create(path: &Path) -> io::Result<File> {
    let mut name: Vec<_> = path.as_os_str().encode_wide().collect();
    if name.contains(&0) {
        return Err(ErrorKind::InvalidInput.into());
    }
    name.push(0);
    let user = User::current()?;
    let acl = user.acl()?;
    let mut descriptor = SECURITY_DESCRIPTOR::default();
    let sd = ptr::from_mut(&mut descriptor).cast();
    // SAFETY: the descriptor borrows the SID and ACL until CreateFileW returns.
    // CREATE_NEW prevents a pre-existing file from bypassing the descriptor.
    unsafe {
        check(InitializeSecurityDescriptor(
            sd,
            SECURITY_DESCRIPTOR_REVISION,
        ))?;
        check(SetSecurityDescriptorOwner(sd, user.sid(), 0))?;
        check(SetSecurityDescriptorDacl(sd, 1, acl.as_ptr().cast(), 0))?;
        check(SetSecurityDescriptorControl(
            sd,
            SE_DACL_PROTECTED,
            SE_DACL_PROTECTED,
        ))?;
        let attrs = SECURITY_ATTRIBUTES {
            nLength: size_of::<SECURITY_ATTRIBUTES>() as u32,
            lpSecurityDescriptor: sd,
            bInheritHandle: 0,
        };
        let handle = CreateFileW(
            name.as_ptr(),
            flags(&[GENERIC_READ, GENERIC_WRITE]),
            flags(&[FILE_SHARE_READ, FILE_SHARE_WRITE, FILE_SHARE_DELETE]),
            &attrs,
            CREATE_NEW,
            FILE_ATTRIBUTE_NORMAL,
            ptr::null_mut(),
        );
        if handle == INVALID_HANDLE_VALUE {
            return Err(io::Error::last_os_error());
        }
        Ok(File::from_raw_handle(handle))
    }
}

pub(super) fn configure(options: &mut OpenOptions, lock: bool) {
    let write = if lock { GENERIC_WRITE } else { 0 };
    options
        .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
        .access_mode(flags(&[GENERIC_READ, WRITE_DAC, write]));
}

fn private(file: &File, user: &User) -> io::Result<bool> {
    let mut info = BY_HANDLE_FILE_INFORMATION::default();
    let (mut owner, mut acl, mut sd) = (ptr::null_mut(), ptr::null_mut(), ptr::null_mut());
    // SAFETY: the handle is borrowed for both queries. The owner and ACL
    // returned by GetSecurityInfo are read only until LocalFree releases sd.
    unsafe {
        check(GetFileInformationByHandle(file.as_raw_handle(), &mut info))?;
        if info.nNumberOfLinks != 1 || info.dwFileAttributes & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
            return Err(ErrorKind::PermissionDenied.into());
        }
        status(GetSecurityInfo(
            file.as_raw_handle(),
            SE_FILE_OBJECT,
            flags(&[OWNER_SECURITY_INFORMATION, DACL_SECURITY_INFORMATION]),
            &mut owner,
            ptr::null_mut(),
            &mut acl,
            ptr::null_mut(),
            &mut sd,
        ))?;
        let result = match ptr::NonNull::new(owner) {
            Some(owner) if EqualSid(user.sid(), owner.as_ptr()) != 0 => single_owner(sd, acl, user),
            _ => Err(ErrorKind::PermissionDenied.into()),
        };
        LocalFree(sd);
        result
    }
}

// SAFETY: sd and its possibly null DACL remain live until private releases sd.
unsafe fn single_owner(sd: *mut std::ffi::c_void, acl: *const ACL, user: &User) -> io::Result<bool> {
    let (mut control, mut revision) = (0, 0);
    unsafe {
        check(GetSecurityDescriptorControl(
            sd,
            &mut control,
            &mut revision,
        ))?;
        if control & SE_DACL_PROTECTED == 0 {
            return Ok(false);
        }
        matches_owner_acl(acl, user)
    }
}

// SAFETY: acl points to a valid, live ACL.
unsafe fn acl_size(acl: *const ACL) -> io::Result<ACL_SIZE_INFORMATION> {
    let mut size = ACL_SIZE_INFORMATION::default();
    unsafe {
        check(GetAclInformation(
            acl,
            ptr::from_mut(&mut size).cast(),
            size_of::<ACL_SIZE_INFORMATION>() as u32,
            AclSizeInformation,
        ))?;
    }
    Ok(size)
}

// SAFETY: acl is null or borrowed from a live descriptor or ACL buffer.
unsafe fn matches_owner_acl(acl: *const ACL, user: &User) -> io::Result<bool> {
    if acl.is_null() || unsafe { IsValidAcl(acl) } == 0 {
        return Ok(false);
    }
    let size = unsafe { acl_size(acl) }?;
    if size.AceCount != 1 {
        return Ok(false);
    }
    let expected = user.acl()?;
    let len = size.AclBytesInUse as usize;
    let header = size_of::<ACL>();
    if len <= header || len > size_of_val(&*expected)
        || size.AclBytesInUse != unsafe { acl_size(expected.as_ptr().cast()) }?.AclBytesInUse
    {
        return Ok(false);
    }
    // Both ACLs contain exactly one entry of the same validated length. Compare
    // its type, flags, mask and SID together, ignoring header and unused capacity.
    unsafe {
        let actual = std::slice::from_raw_parts(acl.cast::<u8>(), len);
        let owner = std::slice::from_raw_parts(expected.as_ptr().cast::<u8>(), len);
        Ok(actual[header..] == owner[header..])
    }
}

pub(super) fn protect(file: &File) -> io::Result<()> {
    let user = User::current()?;
    if !private(file, &user)? {
        let acl = user.acl()?;
        // SAFETY: restrict only this verified owner's open regular file. The
        // ACL stays alive until the synchronous handle operation completes.
        unsafe {
            status(SetSecurityInfo(
                file.as_raw_handle(),
                SE_FILE_OBJECT,
                flags(&[DACL_SECURITY_INFORMATION, PROTECTED_DACL_SECURITY_INFORMATION]),
                ptr::null_mut(),
                ptr::null_mut(),
                acl.as_ptr().cast(),
                ptr::null(),
            ))?;
        }
        if !private(file, &user)? {
            return Err(ErrorKind::PermissionDenied.into());
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn failed_calls_and_overlapping_access_flags_are_preserved() {
        assert!(check(0).is_err());
        check(1).unwrap();
        assert_eq!(status(5).unwrap_err().raw_os_error(), Some(5));
        status(0).unwrap();
        assert_eq!(flags(&[GENERIC_READ, GENERIC_WRITE, GENERIC_READ]), 0xc000_0000);
        assert_eq!(flags(&[FILE_SHARE_READ, FILE_SHARE_WRITE, FILE_SHARE_DELETE]), 7);
    }

    #[test]
    fn only_one_plain_full_access_entry_for_the_owner_matches() -> io::Result<()> {
        use windows_sys::Win32::Security::{AddAccessAllowedAceEx, OBJECT_INHERIT_ACE};
        let user = User::current()?;
        let mut buf = [0u32; 64]; // Room for two entries even with maximum-length SIDs.
        let capacity = size_of_val(&buf) as u32;
        let acl = buf.as_mut_ptr().cast();
        // SAFETY: the aligned ACL buffer and the token outlive all calls.
        unsafe {
            assert!(!matches_owner_acl(ptr::null(), &user)?);
            check(InitializeAcl(acl, capacity, ACL_REVISION))?;
            check(AddAccessAllowedAce(acl, ACL_REVISION, FILE_ALL_ACCESS, user.sid()))?;
            assert!(matches_owner_acl(acl, &user)?);
            check(AddAccessAllowedAce(acl, ACL_REVISION, FILE_ALL_ACCESS, user.sid()))?;
            assert!(!matches_owner_acl(acl, &user)?);
            for (flags, mask) in [(0, GENERIC_READ), (OBJECT_INHERIT_ACE, FILE_ALL_ACCESS)] {
                check(InitializeAcl(acl, capacity, ACL_REVISION))?;
                assert!(!matches_owner_acl(acl, &user)?);
                check(AddAccessAllowedAceEx(acl, ACL_REVISION, flags, mask, user.sid()))?;
                assert!(!matches_owner_acl(acl, &user)?);
            }
        }
        Ok(())
    }

    #[test]
    fn replacement_stays_private_and_linked_files_are_refused() -> io::Result<()> {
        let user = User::current()?;
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("history");
        for _ in 0..2 {
            let file = tempfile::Builder::new().make_in(dir.path(), create)?;
            assert!(private(file.as_file(), &user)?);
            let _peer = OpenOptions::new().read(true).write(true).open(file.path())?;
            file.persist(&path)?;
            assert!(private(&File::open(&path)?, &user)?);
        }
        std::fs::hard_link(&path, dir.path().join("alias"))?;
        assert!(protect(&File::open(&path)?).is_err());
        Ok(())
    }

    #[test]
    fn an_unrelated_sid_cannot_claim_the_history_file() -> io::Result<()> {
        use windows_sys::Win32::Security::{CreateWellKnownSid, WinLocalSid, WinWorldSid};
        let mut user = User::current()?;
        let file = tempfile::Builder::new().make(create)?;
        let mut bytes = SECURITY_MAX_SID_SIZE;
        let mut sid = [0u32; SECURITY_MAX_SID_SIZE as usize / 4];
        // SAFETY: the SID buffer stays live for the comparison and holds the maximum SID.
        unsafe {
            check(CreateWellKnownSid(WinWorldSid, ptr::null_mut(), sid.as_mut_ptr().cast(), &mut bytes))?;
        }
        let owner_acl = user.acl()?;
        user.token.User.Sid = sid.as_mut_ptr().cast();
        // SAFETY: both the original ACL and the replacement SID remain live.
        assert!(!unsafe { matches_owner_acl(owner_acl.as_ptr().cast(), &user) }?);
        assert_eq!(private(file.as_file(), &user).unwrap_err().kind(), ErrorKind::PermissionDenied);

        // An equally long SID must fail on the entry's contents alone.
        let world_acl = user.acl()?;
        let world_len = bytes;
        bytes = SECURITY_MAX_SID_SIZE;
        unsafe {
            check(CreateWellKnownSid(WinLocalSid, ptr::null_mut(), user.sid(), &mut bytes))?;
            assert_eq!(bytes, world_len);
            assert!(!matches_owner_acl(world_acl.as_ptr().cast(), &user)?);
        }
        Ok(())
    }

    #[test]
    fn inherited_permissions_are_tightened_before_reading() -> io::Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("existing");
        std::fs::write(&path, b"legacy")?;
        let mut options = OpenOptions::new();
        options.read(true);
        configure(&mut options, false);
        protect(&options.open(&path)?)?;
        assert!(private(&File::open(&path)?, &*User::current()?)?);
        Ok(())
    }
}
