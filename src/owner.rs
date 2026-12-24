//! 所有者による除外。リンク先ではなく項目自身のセキュリティ情報を照会する。
use std::collections::HashMap;
use std::ffi::c_void;
use std::fs::OpenOptions;
use std::os::windows::fs::OpenOptionsExt;
use std::os::windows::io::AsRawHandle;
use std::path::Path;
use std::sync::{Mutex, OnceLock};

pub const REASON: &str = "所有者 CodexSandboxOffline（フォルダは配下全体）";

#[link(name = "advapi32")]
extern "system" {
    fn GetSecurityInfo(
        handle: *mut c_void,
        kind: u32,
        info: u32,
        owner: *mut *mut c_void,
        group: *mut *mut c_void,
        dacl: *mut *mut c_void,
        sacl: *mut *mut c_void,
        descriptor: *mut *mut c_void,
    ) -> u32;
    fn GetLengthSid(sid: *const c_void) -> u32;
    fn LookupAccountSidW(
        system: *const u16,
        sid: *const c_void,
        name: *mut u16,
        name_len: *mut u32,
        domain: *mut u16,
        domain_len: *mut u32,
        usage: *mut u32,
    ) -> i32;
}
#[link(name = "kernel32")]
extern "system" {
    fn LocalFree(memory: *mut c_void) -> *mut c_void;
}

struct Descriptor(*mut c_void);
impl Drop for Descriptor {
    fn drop(&mut self) {
        unsafe {
            LocalFree(self.0);
        }
    }
}

/// Windows が名前解決できない SID はエラーとし、黙って対象へ含めない。
pub fn excluded(path: &Path, enabled: bool) -> Result<bool, String> {
    if !enabled {
        return Ok(false);
    }
    #[cfg(test)]
    if let Some(result) = TEST_PATHS.with(|paths| {
        paths
            .borrow()
            .as_ref()
            .map(|paths| paths.iter().any(|p| p == path))
    }) {
        return Ok(result);
    }
    check(path).map_err(|e| format!("{} の所有者を確認できません: {e}", path.display()))
}

// 所有者設定の変更権限に依存せず、走査・圧縮までの除外経路を検証する。
#[cfg(test)]
thread_local! {
    static TEST_PATHS: std::cell::RefCell<Option<Vec<std::path::PathBuf>>> = const { std::cell::RefCell::new(None) };
}
#[cfg(test)]
pub struct TestOwners;
#[cfg(test)]
impl Drop for TestOwners {
    fn drop(&mut self) {
        TEST_PATHS.with(|paths| *paths.borrow_mut() = None);
    }
}
#[cfg(test)]
pub fn test_owners(paths: Vec<std::path::PathBuf>) -> TestOwners {
    TEST_PATHS.with(|value| *value.borrow_mut() = Some(paths));
    TestOwners
}

fn check(path: &Path) -> Result<bool, String> {
    // READ_CONTROL / BACKUP_SEMANTICS / OPEN_REPARSE_POINT。内容の読み取り権限は不要。
    let file = OpenOptions::new()
        .access_mode(0x0002_0000)
        .share_mode(7)
        .custom_flags(0x0220_0000)
        .open(path)
        .map_err(|e| e.to_string())?;
    let mut sid = std::ptr::null_mut();
    let mut descriptor = std::ptr::null_mut();
    let result = unsafe {
        GetSecurityInfo(
            file.as_raw_handle(),
            1,
            1,
            &mut sid,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            &mut descriptor,
        )
    };
    let _descriptor = Descriptor(descriptor);
    if result != 0 {
        return Err(std::io::Error::from_raw_os_error(result as i32).to_string());
    }
    if sid.is_null() {
        return Err("所有者 SID がありません".into());
    }
    let key = unsafe { std::slice::from_raw_parts(sid as *const u8, GetLengthSid(sid) as usize) }
        .to_vec();
    let text = path.to_string_lossy().replace('/', "\\");
    let unc = text
        .strip_prefix("\\\\?\\UNC\\")
        .or_else(|| text.strip_prefix("\\\\"));
    let server = unc
        .and_then(|p| p.split('\\').next())
        .filter(|p| *p != "?")
        .map(|p| format!("\\\\{p}"))
        .unwrap_or_default();
    type OwnerCache = HashMap<(String, Vec<u8>), bool>;
    static CACHE: OnceLock<Mutex<OwnerCache>> = OnceLock::new();
    let cache = CACHE.get_or_init(|| Mutex::new(HashMap::new()));
    if let Some(value) = cache
        .lock()
        .map_err(|e| e.to_string())?
        .get(&(server.clone(), key.clone()))
    {
        return Ok(*value);
    }
    let system: Vec<u16> = server.encode_utf16().chain(Some(0)).collect();
    let system_ptr = if server.is_empty() {
        std::ptr::null()
    } else {
        system.as_ptr()
    };
    let mut name_len = 0;
    let mut domain_len = 0;
    let mut usage = 0;
    unsafe {
        LookupAccountSidW(
            system_ptr,
            sid,
            std::ptr::null_mut(),
            &mut name_len,
            std::ptr::null_mut(),
            &mut domain_len,
            &mut usage,
        );
    }
    let error = std::io::Error::last_os_error();
    if error.raw_os_error() != Some(122) {
        return Err(error.to_string());
    }
    let mut name = vec![0u16; name_len as usize];
    let mut domain = vec![0u16; domain_len as usize];
    if unsafe {
        LookupAccountSidW(
            system_ptr,
            sid,
            name.as_mut_ptr(),
            &mut name_len,
            domain.as_mut_ptr(),
            &mut domain_len,
            &mut usage,
        )
    } == 0
    {
        return Err(std::io::Error::last_os_error().to_string());
    }
    let excluded = String::from_utf16_lossy(&name[..name_len as usize])
        .eq_ignore_ascii_case("CodexSandboxOffline");
    cache
        .lock()
        .map_err(|e| e.to_string())?
        .insert((server, key), excluded);
    Ok(excluded)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn disabled_does_not_query_missing_path() {
        assert!(!excluded(Path::new("Z:\\missing-owner-test"), false).unwrap());
    }
    #[test]
    fn enabled_reports_missing_path() {
        assert!(excluded(Path::new("Z:\\missing-owner-test"), true).is_err());
    }
    #[test]
    fn reads_real_owner_without_reading_contents() {
        assert!(excluded(&std::env::current_exe().unwrap(), true).is_ok());
    }
}
