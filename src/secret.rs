#[cfg(windows)]
mod win_dpapi {
    use std::ffi::c_void;
    use std::ptr;

    #[repr(C)]
    pub struct DataBlob {
        pub cb_data: u32,
        pub pb_data: *mut u8,
    }

    const CRYPTPROTECT_UI_FORBIDDEN: u32 = 0x01;

    #[link(name = "crypt32")]
    extern "system" {
        fn CryptProtectData(
            p_data_in: *const DataBlob,
            sz_data_descr: *const u16,
            p_optional_entropy: *const DataBlob,
            pv_reserved: *mut c_void,
            p_prompt_struct: *mut c_void,
            dw_flags: u32,
            p_data_out: *mut DataBlob,
        ) -> i32;

        fn CryptUnprotectData(
            p_data_in: *const DataBlob,
            ppsz_data_descr: *mut *mut u16,
            p_optional_entropy: *const DataBlob,
            pv_reserved: *mut c_void,
            p_prompt_struct: *mut c_void,
            dw_flags: u32,
            p_data_out: *mut DataBlob,
        ) -> i32;
    }

    #[link(name = "kernel32")]
    extern "system" {
        fn LocalFree(hmem: *mut c_void) -> *mut c_void;
    }

    pub fn protect(bytes: &[u8]) -> Result<Vec<u8>, String> {
        let in_blob = DataBlob {
            cb_data: u32::try_from(bytes.len()).map_err(|_| "Secret too large".to_string())?,
            pb_data: bytes.as_ptr() as *mut u8,
        };
        let mut out_blob = DataBlob {
            cb_data: 0,
            pb_data: ptr::null_mut(),
        };
        let ok = unsafe {
            CryptProtectData(
                &in_blob,
                ptr::null(),
                ptr::null(),
                ptr::null_mut(),
                ptr::null_mut(),
                CRYPTPROTECT_UI_FORBIDDEN,
                &mut out_blob,
            )
        };
        if ok == 0 || out_blob.pb_data.is_null() {
            return Err("Windows DPAPI CryptProtectData failed".to_string());
        }
        let slice = unsafe { std::slice::from_raw_parts(out_blob.pb_data, out_blob.cb_data as usize) };
        let result = slice.to_vec();
        unsafe {
            LocalFree(out_blob.pb_data as *mut c_void);
        }
        Ok(result)
    }

    pub fn unprotect(bytes: &[u8]) -> Result<Vec<u8>, String> {
        let in_blob = DataBlob {
            cb_data: u32::try_from(bytes.len()).map_err(|_| "Ciphertext too large".to_string())?,
            pb_data: bytes.as_ptr() as *mut u8,
        };
        let mut out_blob = DataBlob {
            cb_data: 0,
            pb_data: ptr::null_mut(),
        };
        let ok = unsafe {
            CryptUnprotectData(
                &in_blob,
                ptr::null_mut(),
                ptr::null(),
                ptr::null_mut(),
                ptr::null_mut(),
                CRYPTPROTECT_UI_FORBIDDEN,
                &mut out_blob,
            )
        };
        if ok == 0 || out_blob.pb_data.is_null() {
            return Err("Windows DPAPI CryptUnprotectData failed".to_string());
        }
        let slice = unsafe { std::slice::from_raw_parts_mut(out_blob.pb_data, out_blob.cb_data as usize) };
        let result = slice.to_vec();
        for b in slice.iter_mut() {
            unsafe { ptr::write_volatile(b, 0) };
        }
        unsafe {
            LocalFree(out_blob.pb_data as *mut c_void);
        }
        Ok(result)
    }
}

const DPAPI_PREFIX: &str = "dpapi:";
const KEYCHAIN_PREFIX: &str = "keychain:";
const KEYRING_PREFIX: &str = "keyring:";
const FILE_PREFIX: &str = "file:";

#[cfg(unix)]
const SECRET_SERVICE: &str = "dev.anivideo1shrink.app";

pub fn is_protected(s: &str) -> bool {
    s.starts_with(DPAPI_PREFIX)
        || s.starts_with(KEYCHAIN_PREFIX)
        || s.starts_with(KEYRING_PREFIX)
        || s.starts_with(FILE_PREFIX)
}

#[cfg(any(windows, target_os = "macos"))]
fn hex_encode(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        out.push_str(&format!("{:02x}", b));
    }
    out
}

#[cfg(any(windows, target_os = "macos"))]
fn hex_decode(s: &str) -> Result<Vec<u8>, String> {
    if s.len() % 2 != 0 {
        return Err("Invalid hex secret payload length".to_string());
    }
    let mut out = Vec::with_capacity(s.len() / 2);
    let raw = s.as_bytes();
    for i in (0..raw.len()).step_by(2) {
        let pair = std::str::from_utf8(&raw[i..i + 2])
            .map_err(|_| "Invalid UTF-8 in hex secret payload".to_string())?;
        let byte = u8::from_str_radix(pair, 16)
            .map_err(|_| "Invalid hex character in secret payload".to_string())?;
        out.push(byte);
    }
    Ok(out)
}

#[cfg(unix)]
mod unix_secret {
    use super::{hex_decode, hex_encode, FILE_PREFIX, KEYCHAIN_PREFIX, KEYRING_PREFIX, SECRET_SERVICE};
    use std::fs;
    use std::io::Write;
    use std::os::unix::fs::PermissionsExt;
    use std::path::PathBuf;
    use std::process::{Command, Stdio};

    fn is_valid_id(id: &str) -> bool {
        !id.is_empty()
            && id
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
    }

    fn secret_file_path(id: &str) -> Result<PathBuf, String> {
        if !is_valid_id(id) {
            return Err("Invalid secret identifier".to_string());
        }
        Ok(crate::config::app_data_dir().join(".secrets").join(id))
    }

    fn write_secret_file(id: &str, plaintext: &str) -> Result<String, String> {
        let path = secret_file_path(id)?;
        let dir = path
            .parent()
            .ok_or_else(|| "Missing secret directory parent".to_string())?;
        fs::create_dir_all(dir)
            .map_err(|e| format!("Failed creating secret dir {:?}: {}", dir, e))?;
        let _ = fs::set_permissions(dir, fs::Permissions::from_mode(0o700));

        let tmp = dir.join(format!(".{}.tmp", id));
        {
            let mut f = fs::File::create(&tmp)
                .map_err(|e| format!("Failed creating secret temp file: {}", e))?;
            f.set_permissions(fs::Permissions::from_mode(0o600))
                .map_err(|e| format!("Failed setting secret file permissions: {}", e))?;
            f.write_all(plaintext.as_bytes())
                .map_err(|e| format!("Failed writing secret file: {}", e))?;
            let _ = f.sync_all();
        }
        fs::rename(&tmp, &path).map_err(|e| {
            let _ = fs::remove_file(&tmp);
            format!("Failed finalizing secret file: {}", e)
        })?;
        Ok(format!("{}{}", FILE_PREFIX, id))
    }

    fn read_secret_file(id: &str) -> Result<String, String> {
        let path = secret_file_path(id)?;
        fs::read_to_string(&path).map_err(|e| format!("Failed reading stored secret: {}", e))
    }

    fn delete_secret_file(id: &str) {
        if let Ok(path) = secret_file_path(id) {
            let _ = fs::remove_file(path);
        }
    }

    #[cfg(target_os = "macos")]
    fn try_store_macos_keychain(id: &str, plaintext: &str) -> Result<(), String> {
        let mut child = Command::new("/usr/bin/security")
            .arg("-i")
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|e| format!("Failed spawning security CLI: {}", e))?;
        if let Some(mut stdin) = child.stdin.take() {
            let encoded = hex_encode(plaintext.as_bytes());
            let cmd_line = format!(
                "add-generic-password -U -s {} -a {} -w {}\n",
                SECRET_SERVICE, id, encoded
            );
            stdin
                .write_all(cmd_line.as_bytes())
                .map_err(|e| format!("Failed writing to security stdin: {}", e))?;
        }
        let out = child
            .wait_with_output()
            .map_err(|e| format!("Failed waiting for security CLI: {}", e))?;
        if out.status.success() {
            Ok(())
        } else {
            Err("macOS Keychain add-generic-password failed".to_string())
        }
    }

    #[cfg(target_os = "macos")]
    fn read_macos_keychain(id: &str) -> Result<String, String> {
        if !is_valid_id(id) {
            return Err("Invalid keychain secret id".to_string());
        }
        let out = Command::new("/usr/bin/security")
            .args(["find-generic-password", "-s", SECRET_SERVICE, "-a", id, "-w"])
            .stdin(Stdio::null())
            .stderr(Stdio::piped())
            .output()
            .map_err(|e| format!("Failed running security CLI: {}", e))?;
        if !out.status.success() {
            return Err("Keychain item not found or locked".to_string());
        }
        let hex_str = String::from_utf8_lossy(&out.stdout).trim().to_string();
        let bytes = hex_decode(&hex_str)?;
        String::from_utf8(bytes).map_err(|_| "Keychain secret is not valid UTF-8".to_string())
    }

    #[cfg(target_os = "macos")]
    fn delete_macos_keychain(id: &str) {
        if !is_valid_id(id) {
            return;
        }
        let _ = Command::new("/usr/bin/security")
            .args(["delete-generic-password", "-s", SECRET_SERVICE, "-a", id])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
    }

    #[cfg(target_os = "linux")]
    fn try_store_linux_keyring(id: &str, plaintext: &str) -> Result<(), String> {
        let mut child = Command::new("secret-tool")
            .args([
                "store",
                "--label=AniVideo1Shrink qBittorrent",
                "service",
                SECRET_SERVICE,
                "account",
                id,
            ])
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|e| format!("secret-tool unavailable: {}", e))?;
        if let Some(mut stdin) = child.stdin.take() {
            stdin
                .write_all(plaintext.as_bytes())
                .map_err(|e| format!("Failed writing secret-tool stdin: {}", e))?;
        }
        let out = child
            .wait_with_output()
            .map_err(|e| format!("Failed waiting for secret-tool: {}", e))?;
        if out.status.success() {
            Ok(())
        } else {
            Err("secret-tool store failed".to_string())
        }
    }

    #[cfg(target_os = "linux")]
    fn read_linux_keyring(id: &str) -> Result<String, String> {
        if !is_valid_id(id) {
            return Err("Invalid keyring secret id".to_string());
        }
        let out = Command::new("secret-tool")
            .args(["lookup", "service", SECRET_SERVICE, "account", id])
            .stdin(Stdio::null())
            .stderr(Stdio::piped())
            .output()
            .map_err(|e| format!("Failed running secret-tool: {}", e))?;
        if !out.status.success() {
            return Err("Keyring entry not found".to_string());
        }
        String::from_utf8(out.stdout)
            .map_err(|_| "Keyring secret is not valid UTF-8".to_string())
    }

    #[cfg(target_os = "linux")]
    fn delete_linux_keyring(id: &str) {
        if !is_valid_id(id) {
            return;
        }
        let _ = Command::new("secret-tool")
            .args(["clear", "service", SECRET_SERVICE, "account", id])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
    }

    pub fn protect(plaintext: &str) -> Result<String, String> {
        let id = uuid::Uuid::new_v4().simple().to_string();
        #[cfg(target_os = "macos")]
        {
            if try_store_macos_keychain(&id, plaintext).is_ok() {
                return Ok(format!("{}{}", KEYCHAIN_PREFIX, id));
            }
        }
        #[cfg(target_os = "linux")]
        {
            if try_store_linux_keyring(&id, plaintext).is_ok() {
                return Ok(format!("{}{}", KEYRING_PREFIX, id));
            }
        }
        write_secret_file(&id, plaintext)
    }

    pub fn unprotect(stored: &str) -> Result<String, String> {
        if let Some(id) = stored.strip_prefix(FILE_PREFIX) {
            return read_secret_file(id);
        }
        if let Some(id) = stored.strip_prefix(KEYCHAIN_PREFIX) {
            #[cfg(target_os = "macos")]
            {
                return read_macos_keychain(id);
            }
            #[cfg(not(target_os = "macos"))]
            {
                let _ = id;
                return Err("Keychain secrets are only supported on macOS".to_string());
            }
        }
        if let Some(id) = stored.strip_prefix(KEYRING_PREFIX) {
            #[cfg(target_os = "linux")]
            {
                return read_linux_keyring(id);
            }
            #[cfg(not(target_os = "linux"))]
            {
                let _ = id;
                return Err("Keyring secrets are only supported on Linux".to_string());
            }
        }
        Ok(stored.to_string())
    }

    pub fn delete(stored: &str) {
        if let Some(id) = stored.strip_prefix(FILE_PREFIX) {
            delete_secret_file(id);
        } else if let Some(id) = stored.strip_prefix(KEYCHAIN_PREFIX) {
            #[cfg(target_os = "macos")]
            delete_macos_keychain(id);
            #[cfg(not(target_os = "macos"))]
            let _ = id;
        } else if let Some(id) = stored.strip_prefix(KEYRING_PREFIX) {
            #[cfg(target_os = "linux")]
            delete_linux_keyring(id);
            #[cfg(not(target_os = "linux"))]
            let _ = id;
        }
    }
}

pub fn protect_secret(plaintext: &str) -> Result<String, String> {
    if plaintext.is_empty() {
        return Ok(String::new());
    }
    if is_protected(plaintext) {
        return Ok(plaintext.to_string());
    }
    #[cfg(windows)]
    {
        let encrypted = win_dpapi::protect(plaintext.as_bytes())?;
        Ok(format!("{}{}", DPAPI_PREFIX, hex_encode(&encrypted)))
    }
    #[cfg(unix)]
    {
        unix_secret::protect(plaintext)
    }
    #[cfg(not(any(windows, unix)))]
    {
        Ok(plaintext.to_string())
    }
}

pub fn unprotect_secret(stored: &str) -> Result<String, String> {
    if stored.is_empty() {
        return Ok(String::new());
    }
    if let Some(hex_payload) = stored.strip_prefix(DPAPI_PREFIX) {
        #[cfg(windows)]
        {
            let cipher = hex_decode(hex_payload)?;
            let mut plain_bytes = win_dpapi::unprotect(&cipher)?;
            let res = String::from_utf8(plain_bytes.clone())
                .map_err(|_| "Decrypted secret is not valid UTF-8".to_string());
            for b in &mut plain_bytes {
                *b = 0;
            }
            return res;
        }
        #[cfg(not(windows))]
        {
            let _ = hex_payload;
            return Err("DPAPI secrets are only supported on Windows".to_string());
        }
    }
    #[cfg(unix)]
    {
        unix_secret::unprotect(stored)
    }
    #[cfg(not(unix))]
    {
        Ok(stored.to_string())
    }
}

pub fn delete_secret(stored: &str) {
    if stored.is_empty() {
        return;
    }
    #[cfg(unix)]
    unix_secret::delete(stored);
    #[cfg(not(unix))]
    let _ = stored;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_empty_secret_passthrough() {
        assert_eq!(protect_secret("").unwrap(), "");
        assert_eq!(unprotect_secret("").unwrap(), "");
        assert!(!is_protected(""));
    }

    #[test]
    fn test_dpapi_roundtrip_and_idempotency() {
        let sample = "passkey_or_webui_secret_987654";
        let encrypted = protect_secret(sample).unwrap();
        assert!(is_protected(&encrypted));
        assert!(!encrypted.contains(sample));

        let encrypted_again = protect_secret(&encrypted).unwrap();
        assert_eq!(encrypted, encrypted_again);

        let decrypted = unprotect_secret(&encrypted).unwrap();
        assert_eq!(decrypted, sample);
        delete_secret(&encrypted);
    }
}
