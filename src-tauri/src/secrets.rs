use base64::{engine::general_purpose::STANDARD as B64, Engine};
use keyring::Entry;
use rand::RngCore;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::fs;
use std::path::PathBuf;

const SERVICE_NAME: &str = "com.zcnz2026.textorganization";
const LEGACY_ACCOUNT_NAME: &str = "vault";
const MASTER_KEY_ACCOUNT: &str = "vault_master_key_v1";
const VAULT_ENC_MAGIC: &str = "wbvault:v1:";

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct StoredOAuthClient {
    pub client_id: String,
    pub client_secret: String,
    pub auth_uri: String,
    pub token_uri: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct StoredOAuthTokens {
    pub access_token: String,
    pub refresh_token: String,
    pub expires_at: u64,
    pub email: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct SecretVault {
    pub oauth_client: Option<StoredOAuthClient>,
    pub oauth_tokens: Option<StoredOAuthTokens>,
    #[serde(default)]
    pub gemini_keys: Vec<String>,
}

fn hmac_sha256(key: &[u8], data: &[u8]) -> [u8; 32] {
    let mut k_ipad = [0x36u8; 64];
    let mut k_opad = [0x5cu8; 64];
    let eff_key: Vec<u8> = if key.len() > 64 {
        Sha256::digest(key).to_vec()
    } else {
        key.to_vec()
    };
    for (i, &b) in eff_key.iter().enumerate() {
        k_ipad[i] ^= b;
        k_opad[i] ^= b;
    }
    let mut inner = Sha256::new();
    inner.update(k_ipad);
    inner.update(data);
    let inner_hash = inner.finalize();

    let mut outer = Sha256::new();
    outer.update(k_opad);
    outer.update(inner_hash);
    let out = outer.finalize();
    let mut arr = [0u8; 32];
    arr.copy_from_slice(&out);
    arr
}

fn ct_eq_32(a: &[u8; 32], b: &[u8]) -> bool {
    if b.len() != 32 {
        return false;
    }
    let mut diff = 0u8;
    for i in 0..32 {
        diff |= a[i] ^ b[i];
    }
    diff == 0
}

fn xor_keystream(enc_key: &[u8; 32], nonce16: &[u8], input: &[u8]) -> Vec<u8> {
    let mut out = vec![0u8; input.len()];
    let mut counter: u64 = 0;
    let mut offset = 0usize;
    while offset < input.len() {
        let mut msg = Vec::with_capacity(32);
        msg.extend_from_slice(nonce16);
        msg.extend_from_slice(&counter.to_be_bytes());
        msg.extend_from_slice(b"TextOrg::VaultCTR::v1");
        let block = hmac_sha256(enc_key, &msg);
        let take = std::cmp::min(32, input.len() - offset);
        for i in 0..take {
            out[offset + i] = input[offset + i] ^ block[i];
        }
        offset += take;
        counter += 1;
    }
    out
}

fn resolve_vault_dir() -> Option<PathBuf> {
    #[cfg(target_os = "windows")]
    {
        if let Some(local) = std::env::var_os("LOCALAPPDATA") {
            if !local.is_empty() {
                return Some(PathBuf::from(local).join(SERVICE_NAME));
            }
        }
        if let Some(roam) = std::env::var_os("APPDATA") {
            if !roam.is_empty() {
                return Some(PathBuf::from(roam).join(SERVICE_NAME));
            }
        }
    }
    #[cfg(target_os = "macos")]
    {
        if let Some(home) = std::env::var_os("HOME") {
            if !home.is_empty() {
                return Some(
                    PathBuf::from(home)
                        .join("Library")
                        .join("Application Support")
                        .join(SERVICE_NAME),
                );
            }
        }
    }
    #[cfg(not(any(target_os = "windows", target_os = "macos")))]
    {
        if let Some(xdg) = std::env::var_os("XDG_DATA_HOME") {
            if !xdg.is_empty() {
                return Some(PathBuf::from(xdg).join(SERVICE_NAME));
            }
        }
        if let Some(home) = std::env::var_os("HOME") {
            if !home.is_empty() {
                return Some(
                    PathBuf::from(home)
                        .join(".local")
                        .join("share")
                        .join(SERVICE_NAME),
                );
            }
        }
    }
    None
}

fn get_or_create_master_key() -> Result<[u8; 32], String> {
    let entry = Entry::new(SERVICE_NAME, MASTER_KEY_ACCOUNT).map_err(|e| e.to_string())?;
    if let Ok(saved_b64) = entry.get_password() {
        if let Ok(decoded) = B64.decode(saved_b64.trim()) {
            if decoded.len() == 32 {
                let mut key = [0u8; 32];
                key.copy_from_slice(&decoded);
                return Ok(key);
            }
        }
    }
    let mut fresh = [0u8; 32];
    rand::thread_rng().fill_bytes(&mut fresh);
    let encoded = B64.encode(fresh);
    entry.set_password(&encoded).map_err(|e| e.to_string())?;
    Ok(fresh)
}

fn encrypt_vault_payload(master: &[u8; 32], plaintext: &[u8]) -> String {
    let enc_key = hmac_sha256(master, b"enc::wbvault::v1");
    let mac_key = hmac_sha256(master, b"mac::wbvault::v1");
    let mut nonce = [0u8; 16];
    rand::thread_rng().fill_bytes(&mut nonce);
    let ct = xor_keystream(&enc_key, &nonce, plaintext);

    let mut mac_input = Vec::with_capacity(16 + ct.len() + 16);
    mac_input.extend_from_slice(VAULT_ENC_MAGIC.as_bytes());
    mac_input.extend_from_slice(&nonce);
    mac_input.extend_from_slice(&ct);
    let tag = hmac_sha256(&mac_key, &mac_input);

    format!(
        "{}{}:{}:{}",
        VAULT_ENC_MAGIC,
        B64.encode(nonce),
        B64.encode(&ct),
        B64.encode(tag)
    )
}

fn decrypt_vault_payload(master: &[u8; 32], token: &str) -> Option<Vec<u8>> {
    let body = token.trim().strip_prefix(VAULT_ENC_MAGIC)?;
    let mut parts = body.split(':');
    let nonce = B64.decode(parts.next()?).ok()?;
    let ct = B64.decode(parts.next()?).ok()?;
    let tag = B64.decode(parts.next()?).ok()?;
    if parts.next().is_some() || nonce.len() != 16 || tag.len() != 32 {
        return None;
    }
    let enc_key = hmac_sha256(master, b"enc::wbvault::v1");
    let mac_key = hmac_sha256(master, b"mac::wbvault::v1");

    let mut mac_input = Vec::with_capacity(16 + ct.len() + 16);
    mac_input.extend_from_slice(VAULT_ENC_MAGIC.as_bytes());
    mac_input.extend_from_slice(&nonce);
    mac_input.extend_from_slice(&ct);
    let expected_tag = hmac_sha256(&mac_key, &mac_input);
    if !ct_eq_32(&expected_tag, &tag) {
        return None;
    }
    Some(xor_keystream(&enc_key, &nonce, &ct))
}

fn write_restricted_file(path: &PathBuf, content: &str) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).map_err(|e| format!("无法创建凭据目录: {e}"))?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = fs::set_permissions(parent, fs::Permissions::from_mode(0o700));
        }
    }
    let tmp_path = path.with_extension("enc.tmp");
    fs::write(&tmp_path, content.as_bytes()).map_err(|e| format!("写入加密密钥库失败: {e}"))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(&tmp_path, fs::Permissions::from_mode(0o600));
    }
    fs::rename(&tmp_path, path).map_err(|e| format!("更新加密密钥库失败: {e}"))?;
    Ok(())
}

pub fn load_vault() -> SecretVault {
    // 1. Primary unlimited store: OS-Keychain-backed master key + local encrypted `vault.enc`
    if let Some(dir) = resolve_vault_dir() {
        let vault_file = dir.join("vault.enc");
        if vault_file.is_file() {
            if let (Ok(raw_enc), Ok(master)) = (fs::read_to_string(&vault_file), get_or_create_master_key()) {
                if let Some(plain_bytes) = decrypt_vault_payload(&master, &raw_enc) {
                    if let Ok(parsed) = serde_json::from_slice::<SecretVault>(&plain_bytes) {
                        return parsed;
                    }
                }
            }
        }
    }

    // 2. Seamless migration fallback from legacy single-entry keyring (`vault`, capped at 2560 UTF-16 bytes on Windows)
    let Ok(legacy_entry) = Entry::new(SERVICE_NAME, LEGACY_ACCOUNT_NAME) else {
        return SecretVault::default();
    };
    let Ok(raw) = legacy_entry.get_password() else {
        return SecretVault::default();
    };
    serde_json::from_str(&raw).unwrap_or_default()
}

pub fn save_vault(vault: &SecretVault) -> Result<(), String> {
    let json = serde_json::to_string(vault).map_err(|e| e.to_string())?;
    let dir = resolve_vault_dir().ok_or_else(|| "无法定位当前用户本地应用数据目录".to_string())?;
    let master = get_or_create_master_key()?;
    let encrypted = encrypt_vault_payload(&master, json.as_bytes());
    let vault_file = dir.join("vault.enc");
    write_restricted_file(&vault_file, &encrypted)?;

    // Clean up legacy single-entry credential once safely persisted to unlimited encrypted vault
    if let Ok(legacy_entry) = Entry::new(SERVICE_NAME, LEGACY_ACCOUNT_NAME) {
        let _ = legacy_entry.delete_credential();
    }
    Ok(())
}

pub fn mask_secret(s: &str) -> String {
    let t = s.trim();
    if t.chars().count() <= 10 {
        return "****".to_string();
    }
    let start: String = t.chars().take(6).collect();
    let end: String = t
        .chars()
        .rev()
        .take(4)
        .collect::<Vec<_>>()
        .into_iter()
        .rev()
        .collect();
    format!("{start}...{end}")
}
