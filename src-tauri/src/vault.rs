use crate::db;
use crate::error::{err, Result};
use aes_gcm::aead::{Aead, KeyInit};
use aes_gcm::{Aes256Gcm, Nonce};
use argon2::{Algorithm, Argon2, Params, Version};
use base64::{engine::general_purpose::STANDARD, Engine};
use rusqlite::Connection;
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::path::Path;

fn derive(password: &str, salt: &[u8]) -> Result<[u8; 32]> {
    let params = Params::new(19_456, 2, 1, Some(32)).map_err(|e| err(e.to_string()))?;
    let argon = Argon2::new(Algorithm::Argon2id, Version::V0x13, params);
    let mut out = [0u8; 32];
    argon.hash_password_into(password.as_bytes(), salt, &mut out).map_err(|e| err(e.to_string()))?;
    Ok(out)
}

fn verifier(key: &[u8; 32]) -> String {
    STANDARD.encode(Sha256::digest(key))
}

fn random_bytes<const N: usize>() -> Result<[u8; N]> {
    let mut buf = [0u8; N];
    getrandom::getrandom(&mut buf).map_err(|e| err(e.to_string()))?;
    Ok(buf)
}

fn nonce() -> Result<[u8; 12]> {
    random_bytes()
}

pub fn load_plaintext(home: &Path) -> HashMap<String, String> {
    let path = home.join("secrets.json");
    let Ok(text) = std::fs::read_to_string(path) else {
        return HashMap::new();
    };
    serde_json::from_str(&text).unwrap_or_default()
}

pub fn set_passphrase(conn: &Connection, home: &Path, password: &str, secrets: &HashMap<String, String>) -> Result<[u8; 32]> {
    if password.len() < 8 {
        return Err(err("use at least 8 characters"));
    }
    let salt = random_bytes::<16>()?;
    let key = derive(password, &salt)?;
    // The file lands before the verifier. A failed write must not make the next
    // launch skip secrets.json and then save an empty vault.
    write_encrypted(home, &key, secrets)?;
    let tx = conn.unchecked_transaction().map_err(|error| err(error.to_string()))?;
    db::kv_set(&tx, "vault_salt", &STANDARD.encode(salt))?;
    db::kv_set(&tx, "vault_verifier", &verifier(&key))?;
    tx.commit().map_err(|error| err(error.to_string()))?;
    remove_plaintext(home)?;
    Ok(key)
}

pub fn unlock(conn: &Connection, home: &Path, password: &str) -> Result<(Vec<u8>, HashMap<String, String>)> {
    let salt_b64 = db::kv_get(conn, "vault_salt")?.ok_or_else(|| err("no passphrase is set"))?;
    let expect = db::kv_get(conn, "vault_verifier")?.ok_or_else(|| err("no passphrase is set"))?;
    let salt = STANDARD.decode(salt_b64).map_err(|e| err(e.to_string()))?;
    let key = derive(password, &salt)?;
    if verifier(&key) != expect {
        return Err(err("passphrase does not match"));
    }
    let secrets = read_encrypted(home, &key)?;
    Ok((key.to_vec(), secrets))
}

pub fn persist(home: &Path, conn: &Connection, key: Option<&[u8; 32]>, secrets: &HashMap<String, String>) -> Result<()> {
    if let Some(key) = key {
        write_encrypted(home, key, secrets)?;
        remove_plaintext(home)?;
    } else if db::kv_get(conn, "vault_verifier")?.is_none() {
        std::fs::write(home.join("secrets.json"), serde_json::to_string_pretty(secrets)?)?;
    } else {
        return Err(err("unlock the vault before saving a key"));
    }
    Ok(())
}

fn write_encrypted(home: &Path, key: &[u8; 32], secrets: &HashMap<String, String>) -> Result<()> {
    let plain = serde_json::to_string(secrets)?;
    let cipher = Aes256Gcm::new_from_slice(key).map_err(|e| err(e.to_string()))?;
    let n = nonce()?;
    let ct = cipher.encrypt(Nonce::from_slice(&n), plain.as_bytes()).map_err(|e| err(e.to_string()))?;
    let mut blob = n.to_vec();
    blob.extend(ct);
    replace_file(&home.join("secrets.vault"), &blob)
}

fn replace_file(path: &Path, bytes: &[u8]) -> Result<()> {
    let tmp = path.with_extension("vault.tmp");
    std::fs::write(&tmp, bytes).map_err(|error| err(format!("could not write the vault: {error}")))?;
    if std::fs::rename(&tmp, path).is_ok() {
        return Ok(());
    }
    // Windows rename will not replace an existing file. Move the old vault
    // aside first so a failed write still leaves one complete copy.
    let bak = path.with_extension("vault.bak");
    let _ = std::fs::remove_file(&bak);
    if path.exists() && std::fs::rename(path, &bak).is_err() {
        let _ = std::fs::remove_file(&tmp);
        return Err(err("could not write the vault"));
    }
    if std::fs::rename(&tmp, path).is_err() {
        let _ = std::fs::rename(&bak, path);
        return Err(err("could not write the vault"));
    }
    let _ = std::fs::remove_file(&bak);
    Ok(())
}

fn remove_plaintext(home: &Path) -> Result<()> {
    match std::fs::remove_file(home.join("secrets.json")) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(err(format!("could not remove secrets.json: {error}"))),
    }
}

fn read_encrypted(home: &Path, key: &[u8; 32]) -> Result<HashMap<String, String>> {
    let path = home.join("secrets.vault");
    let blob = match std::fs::read(&path) {
        Ok(blob) => blob,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Err(err("vault file is missing")),
        Err(error) => return Err(err(format!("could not read the vault: {error}"))),
    };
    if blob.is_empty() {
        return Err(err("vault file is missing"));
    }
    if blob.len() < 13 {
        return Err(err("vault file is truncated"));
    }
    let cipher = Aes256Gcm::new_from_slice(key).map_err(|e| err(e.to_string()))?;
    let (n, ct) = blob.split_at(12);
    let plain = cipher.decrypt(Nonce::from_slice(n), ct).map_err(|_| err("could not decrypt the vault"))?;
    let text = String::from_utf8(plain).map_err(|e| err(e.to_string()))?;
    serde_json::from_str(&text).map_err(|e| err(e.to_string()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn passphrase_writes_the_vault_before_the_verifier() {
        let home = std::env::temp_dir().join(format!("ronic-vault-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&home);
        std::fs::create_dir_all(&home).unwrap();
        let conn = db::open(&home.join("state.db")).unwrap();
        db::migrate(&conn).unwrap();
        let mut secrets = HashMap::new();
        secrets.insert("k".into(), "v".into());
        set_passphrase(&conn, &home, "correct horse", &secrets).unwrap();
        assert!(home.join("secrets.vault").is_file());
        assert!(!home.join("secrets.vault.tmp").exists());
        assert!(!home.join("secrets.json").exists());
        let (_key, loaded) = unlock(&conn, &home, "correct horse").unwrap();
        assert_eq!(loaded.get("k").map(String::as_str), Some("v"));
        std::fs::remove_file(home.join("secrets.vault")).unwrap();
        let missing = unlock(&conn, &home, "correct horse").unwrap_err();
        assert!(missing.to_string().contains("vault file is missing"), "{missing}");
        let _ = std::fs::remove_dir_all(&home);
    }
}
