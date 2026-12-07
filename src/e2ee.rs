//! LiveSync wire compatibility (livesync-commonlib / octagonal-wheels 0.1.57).
use aes_gcm::{
    AesGcm, KeyInit,
    aead::{
        Aead,
        consts::{U12, U16},
    },
    aes::Aes256,
};
use anyhow::{Context, Result, anyhow, ensure};
use base64::{Engine, engine::general_purpose::STANDARD};
use ring::{digest, hkdf, pbkdf2};
use std::{collections::HashMap, num::NonZeroU32};
use zeroize::Zeroizing;

#[derive(Debug)]
pub struct MissingVaultSalt;

impl std::fmt::Display for MissingVaultSalt {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("LiveSync 缺少 PBKDF2 盐")
    }
}

impl std::error::Error for MissingVaultSalt {}

pub struct Decryptor<'a> {
    passphrase: Option<&'a str>,
    vault_salt: Option<[u8; 32]>,
    master: Option<Zeroizing<[u8; 32]>>,
    legacy: HashMap<([u8; 16], u32), Zeroizing<[u8; 32]>>,
}

impl<'a> Decryptor<'a> {
    pub fn new(passphrase: Option<&'a str>, vault_salt: Option<[u8; 32]>) -> Self {
        Self {
            passphrase,
            vault_salt,
            master: None,
            legacy: HashMap::new(),
        }
    }

    pub fn decrypt(&mut self, data: &str) -> Result<String> {
        let password = self
            .passphrase
            .context("检测到 LiveSync E2EE，请在配置中填写 couchdb.e2ee_passphrase")?;
        let bytes = if let Some(data) = data.strip_prefix("%=") {
            let payload = STANDARD
                .decode(data)
                .context("无效的 LiveSync HKDF 密文编码")?;
            ensure!(payload.len() >= 60, "LiveSync HKDF 密文长度不足");
            let salt = self.vault_salt.ok_or(MissingVaultSalt)?;
            let master = self
                .master
                .get_or_insert_with(|| derive(password.as_bytes(), &salt, 310_000));
            let prk = hkdf::Salt::new(hkdf::HKDF_SHA256, &payload[12..44]).extract(master.as_ref());
            let mut key = Zeroizing::new([0; 32]);
            prk.expand(&[], hkdf::HKDF_SHA256)
                .map_err(|_| auth_error())?
                .fill(key.as_mut())
                .map_err(|_| auth_error())?;
            open::<U12>(&key, &payload[..12], &payload[44..])?
        } else if let Some(data) = data.strip_prefix("%~") {
            let iv = parse_hex::<12>(data.get(..24).context("无效的 LiveSync V3 密文头")?)?;
            let payload = STANDARD
                .decode(&data[24..])
                .context("无效的 LiveSync V3 密文编码")?;
            let mut hash = digest::Context::new(&digest::SHA256);
            hash.update(password.as_bytes());
            hash.update(b"fancySyncForYou!");
            let hash = hash.finish();
            let salt: [u8; 16] = hash.as_ref()[..16].try_into().unwrap();
            let key = derive(password.as_bytes(), &salt, 100_000);
            open::<U12>(&key, &iv, &payload)?
        } else {
            let (iv, salt, payload, json_wrapped) = if let Some(data) = data.strip_prefix('%') {
                let iv = data.get(..32).context("无效的 LiveSync 旧版密文头")?;
                let salt = data.get(32..64).context("无效的 LiveSync 旧版密文头")?;
                (
                    parse_hex::<16>(iv)?,
                    parse_hex::<16>(salt)?,
                    STANDARD
                        .decode(&data[64..])
                        .context("无效的 LiveSync 旧版密文编码")?,
                    false,
                )
            } else if data.starts_with('[') {
                let [payload, iv, salt]: [&str; 3] = serde_json::from_str(data)
                    .map_err(|_| anyhow!("无效的 LiveSync V1 密文结构"))?;
                (
                    parse_hex::<16>(iv)?,
                    parse_hex::<16>(salt)?,
                    STANDARD
                        .decode(payload)
                        .context("无效的 LiveSync V1 密文编码")?,
                    true,
                )
            } else {
                anyhow::bail!("未知的 LiveSync E2EE 密文格式");
            };
            let hash = digest::digest(&digest::SHA256, password.as_bytes());
            // LiveSync calculates dynamic iterations with JavaScript String.length (UTF-16).
            let len = password.encode_utf16().count() as i64;
            let delta = 15 - len;
            let dynamic = (delta.max(0) * 1000 + 121 - delta) as u32;
            let mut decoded = Err(auth_error());
            for rounds in [100_000, dynamic] {
                if self.legacy.len() >= 128 && !self.legacy.contains_key(&(salt, rounds)) {
                    self.legacy.clear();
                }
                let key = self
                    .legacy
                    .entry((salt, rounds))
                    .or_insert_with(|| derive(hash.as_ref(), &salt, rounds));
                decoded = open::<U16>(key, &iv, &payload);
                if decoded.is_ok() {
                    break;
                }
            }
            let plain = decoded?;
            if json_wrapped {
                return serde_json::from_slice(&plain)
                    .map_err(|_| anyhow!("无效的 LiveSync V1 明文结构"));
            }
            plain
        };
        String::from_utf8(bytes).map_err(|_| anyhow!("LiveSync 解密结果不是 UTF-8"))
    }
}

fn parse_hex<const N: usize>(text: &str) -> Result<[u8; N]> {
    let mut out = [0; N];
    hex::decode_to_slice(text, &mut out).context("无效的 LiveSync 密文头编码")?;
    Ok(out)
}

fn auth_error() -> anyhow::Error {
    anyhow!("LiveSync E2EE 解密认证失败，请检查口令、同步参数或数据是否完整")
}

fn derive(password: &[u8], salt: &[u8], rounds: u32) -> Zeroizing<[u8; 32]> {
    let mut key = Zeroizing::new([0; 32]);
    pbkdf2::derive(
        pbkdf2::PBKDF2_HMAC_SHA256,
        NonZeroU32::new(rounds).unwrap(),
        salt,
        password,
        key.as_mut(),
    );
    key
}

fn open<N: aes_gcm::aead::generic_array::ArrayLength<u8>>(
    key: &[u8; 32],
    iv: &[u8],
    payload: &[u8],
) -> Result<Vec<u8>> {
    AesGcm::<Aes256, N>::new(key.into())
        .decrypt(iv.into(), payload)
        .map_err(|_| auth_error())
}
