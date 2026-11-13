use anyhow::{Result, bail};

/// DPAPI ciphertext is stored as ASCII hex so the config stays JSON-friendly.
/// The prefix also makes legacy plaintext values easy to recognize.
pub const DPAPI_PREFIX: &str = "dpapi:v1:";
/// Non-Windows builds use a clearly-marked development obfuscation. The
/// shipping target is Windows; this exists only so the Linux test harness can
/// round-trip secrets.
pub const DEV_PREFIX: &str = "dev:v1:";

pub fn is_encrypted(stored: &str) -> bool {
    stored.starts_with(DPAPI_PREFIX) || stored.starts_with(DEV_PREFIX)
}

pub fn encrypt(plaintext: &str) -> Result<String> {
    if plaintext.is_empty() {
        return Ok(String::new());
    }
    #[cfg(windows)]
    {
        let ciphertext = dpapi_encrypt(plaintext.as_bytes())?;
        Ok(format!("{DPAPI_PREFIX}{}", to_hex(&ciphertext)))
    }
    #[cfg(not(windows))]
    {
        let ciphertext = dev_encrypt(plaintext.as_bytes());
        Ok(format!("{DEV_PREFIX}{}", to_hex(&ciphertext)))
    }
}

/// Decrypt an encrypted value, or return legacy plaintext unchanged. Callers
/// can use [`is_encrypted`] to decide whether to warn about old plaintext.
pub fn decrypt(stored: &str) -> Result<String> {
    if stored.is_empty() {
        return Ok(String::new());
    }
    if let Some(hex) = stored.strip_prefix(DPAPI_PREFIX) {
        let ciphertext = from_hex(hex)?;
        #[cfg(windows)]
        {
            return String::from_utf8(dpapi_decrypt(&ciphertext)?)
                .map_err(|_| anyhow::anyhow!("解密后的 Key 不是有效 UTF-8"));
        }
        #[cfg(not(windows))]
        {
            let _ = ciphertext;
            bail!("此配置由 Windows DPAPI 加密，当前平台无法解密；请在 Windows 上重新填写 Key");
        }
    }
    if let Some(hex) = stored.strip_prefix(DEV_PREFIX) {
        let ciphertext = from_hex(hex)?;
        return String::from_utf8(dev_decrypt(&ciphertext))
            .map_err(|_| anyhow::anyhow!("解密后的 Key 不是有效 UTF-8"));
    }
    Ok(stored.to_owned())
}

fn to_hex(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut output = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        output.push(HEX[(byte >> 4) as usize] as char);
        output.push(HEX[(byte & 0x0f) as usize] as char);
    }
    output
}

fn from_hex(text: &str) -> Result<Vec<u8>> {
    if text.len() & 1 != 0 {
        bail!("加密数据长度不是偶数");
    }
    let bytes = text.as_bytes();
    let mut output = Vec::with_capacity(bytes.len() / 2);
    for pair in bytes.as_chunks::<2>().0 {
        let high = hex_digit(pair[0])?;
        let low = hex_digit(pair[1])?;
        output.push((high << 4) | low);
    }
    Ok(output)
}

fn hex_digit(byte: u8) -> Result<u8> {
    match byte {
        b'0'..=b'9' => Ok(byte - b'0'),
        b'a'..=b'f' => Ok(byte - b'a' + 10),
        b'A'..=b'F' => Ok(byte - b'A' + 10),
        _ => bail!("加密数据包含非法十六进制字符"),
    }
}

fn dev_encrypt(bytes: &[u8]) -> Vec<u8> {
    const KEY: &[u8] = b"get-srt-gui-dev-only";
    bytes
        .iter()
        .enumerate()
        .map(|(index, byte)| byte ^ KEY[index % KEY.len()])
        .collect()
}

fn dev_decrypt(bytes: &[u8]) -> Vec<u8> {
    dev_encrypt(bytes)
}

#[cfg(windows)]
fn dpapi_encrypt(plaintext: &[u8]) -> Result<Vec<u8>> {
    use windows_sys::Win32::Foundation::{HLOCAL, LocalFree};
    use windows_sys::Win32::Security::Cryptography::{
        CRYPT_INTEGER_BLOB, CRYPTPROTECT_UI_FORBIDDEN, CryptProtectData,
    };

    let mut input_bytes = plaintext.to_vec();
    let input = CRYPT_INTEGER_BLOB {
        cbData: input_bytes.len() as u32,
        pbData: input_bytes.as_mut_ptr(),
    };
    let mut entropy_bytes = b"get-srt-gui-v1".to_vec();
    let entropy = CRYPT_INTEGER_BLOB {
        cbData: entropy_bytes.len() as u32,
        pbData: entropy_bytes.as_mut_ptr(),
    };
    let mut output = CRYPT_INTEGER_BLOB::default();
    let ok = unsafe {
        CryptProtectData(
            &input,
            std::ptr::null(),
            &entropy,
            std::ptr::null(),
            std::ptr::null(),
            CRYPTPROTECT_UI_FORBIDDEN,
            &mut output,
        )
    };
    if ok == 0 {
        bail!(
            "Windows DPAPI 加密失败：{}",
            std::io::Error::last_os_error()
        );
    }
    let result =
        unsafe { std::slice::from_raw_parts(output.pbData, output.cbData as usize).to_vec() };
    unsafe {
        LocalFree(output.pbData as HLOCAL);
    }
    input_bytes.fill(0);
    entropy_bytes.fill(0);
    Ok(result)
}

#[cfg(windows)]
fn dpapi_decrypt(ciphertext: &[u8]) -> Result<Vec<u8>> {
    use windows_sys::Win32::Foundation::{HLOCAL, LocalFree};
    use windows_sys::Win32::Security::Cryptography::{
        CRYPT_INTEGER_BLOB, CRYPTPROTECT_UI_FORBIDDEN, CryptUnprotectData,
    };

    let mut input_bytes = ciphertext.to_vec();
    let input = CRYPT_INTEGER_BLOB {
        cbData: input_bytes.len() as u32,
        pbData: input_bytes.as_mut_ptr(),
    };
    let mut entropy_bytes = b"get-srt-gui-v1".to_vec();
    let entropy = CRYPT_INTEGER_BLOB {
        cbData: entropy_bytes.len() as u32,
        pbData: entropy_bytes.as_mut_ptr(),
    };
    let mut output = CRYPT_INTEGER_BLOB::default();
    let ok = unsafe {
        CryptUnprotectData(
            &input,
            std::ptr::null_mut(),
            &entropy,
            std::ptr::null(),
            std::ptr::null(),
            CRYPTPROTECT_UI_FORBIDDEN,
            &mut output,
        )
    };
    if ok == 0 {
        bail!(
            "Windows DPAPI 解密失败：{}",
            std::io::Error::last_os_error()
        );
    }
    let result =
        unsafe { std::slice::from_raw_parts(output.pbData, output.cbData as usize).to_vec() };
    unsafe {
        LocalFree(output.pbData as HLOCAL);
    }
    input_bytes.fill(0);
    entropy_bytes.fill(0);
    Ok(result)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn empty_value_stays_empty() {
        assert_eq!(encrypt("").expect("encrypt empty"), "");
        assert_eq!(decrypt("").expect("decrypt empty"), "");
    }

    #[test]
    fn round_trips_secret_and_does_not_contain_plaintext() {
        let encrypted = encrypt("sk-test-secret").expect("encrypt");

        assert!(is_encrypted(&encrypted));
        assert!(!encrypted.contains("sk-test-secret"));
        assert_eq!(decrypt(&encrypted).expect("decrypt"), "sk-test-secret");
    }

    #[test]
    fn returns_legacy_plaintext_unchanged() {
        assert!(!is_encrypted("sk-legacy"));
        assert_eq!(decrypt("sk-legacy").expect("decrypt legacy"), "sk-legacy");
    }

    #[test]
    fn rejects_malformed_hex() {
        assert!(decrypt("dpapi:v1:xyz").is_err());
        assert!(decrypt("dev:v1:0").is_err());
    }

    #[cfg(not(windows))]
    #[test]
    fn dpapi_prefix_is_rejected_without_windows() {
        assert!(decrypt("dpapi:v1:00").is_err());
    }
}
