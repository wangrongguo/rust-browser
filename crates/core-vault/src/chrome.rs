//! 从 Chrome 的 `Login Data`（SQLite）导入已保存密码。
//!
//! 这条路径属于需求三「直接加载 Chrome 保存的网站密码」，但它是**导入**而非**共享**：
//! 读出明文后写进本产品自己的保险库，之后与 Chrome 无关。
//!
//! # 加密格式（macOS，实测 Chrome 141 / profile 数据）
//!
//! Chrome 在 macOS 上把口令加密成 `v10` 前缀的二进制：
//!
//! ```text
//! blob = "v10" || AES-128-CBC(plaintext, key, iv = 0x20 * 16)
//! key  = PBKDF2-HMAC-SHA1("Chrome Safe Storage" 口令, salt = "saltysalt", c = 1003, dkLen = 16)
//! ```
//!
//! 「Chrome Safe Storage」口令本身存在 macOS 钥匙串里
//! （service = `Chrome Safe Storage`，account = `Chrome`），
//! **首次读取必然弹出系统授权框**，这是 macOS 的强制设计，无法绕过。
//!
//! # 为什么必须先判 `v20`
//!
//! Chrome 127+ 起在 Windows 上引入 App-Bound Encryption（`v20`），
//! 密钥与会话绑定、且受进程路径白名单约束，AES 直解不再成立。
//! macOS 目前实测仍是 `v10`，但**这个判定必须留在代码里**：
//! 一旦 Chrome 升级换了方案，我们要给出明确错误，而不是解出乱码再被当成 bug 排查。
//!
//! # 红线（对应开发文档 §11）
//!
//! `ChromeKey` 不实现 `Debug`/`Display`，也不实现 `Clone`；
//! 解密结果一律包成 [`Secret`]，不做批量导出。

#[cfg(test)]
use aes::cipher::BlockEncryptMut;
use aes::cipher::{block_padding::Pkcs7, BlockDecryptMut, KeyIvInit};
use zeroize::Zeroizing;

use crate::Secret;

/// macOS / Linux 上 Chrome 使用的口令前缀。
const PREFIX_V10: &[u8] = b"v10";
/// App-Bound Encryption 前缀（目前见于 Windows，检出即拒绝）。
const PREFIX_V20: &[u8] = b"v20";

/// PBKDF2 参数：Chrome 自 2013 年起未变。
const PBKDF2_SALT: &[u8] = b"saltysalt";
const PBKDF2_ITERATIONS: u32 = 1003;
const KEY_LEN: usize = 16;
/// v10 的 IV 是 16 个空格——不是零，也不是随机。
const IV: [u8; 16] = [0x20; 16];

type Aes128CbcDec = cbc::Decryptor<aes::Aes128>;
#[cfg(test)]
type Aes128CbcEnc = cbc::Encryptor<aes::Aes128>;

/// Chrome 密文里声明的加密方案。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ChromeScheme {
    /// 经典方案：PBKDF2 派生密钥 + AES-128-CBC。
    V10,
    /// App-Bound Encryption：本模块**不支持**，读到即拒绝。
    V20,
}

/// 从密文前缀识别方案。前缀未知（含空串）返回 `None`。
pub fn scheme_of(blob: &[u8]) -> Option<ChromeScheme> {
    if blob.len() >= 3 && &blob[..3] == PREFIX_V10 {
        Some(ChromeScheme::V10)
    } else if blob.len() >= 3 && &blob[..3] == PREFIX_V20 {
        Some(ChromeScheme::V20)
    } else {
        None
    }
}

/// Chrome 主密钥。
///
/// 刻意不实现 `Debug` / `Display` / `Clone`：一旦能 `{:?}`，密钥就可能进日志。
/// 需要传递时借用即可。
pub struct ChromeKey {
    key: Zeroizing<[u8; KEY_LEN]>,
}

impl ChromeKey {
    /// 由钥匙串里的「Chrome Safe Storage」口令派生。
    ///
    /// 口令为空时仍然派生（PBKDF2 对空口令有定义），Chrome 在未设置钥匙串项的
    /// 环境里也确实会用空口令，此时密文依然可解——不要因为口令为空就报错。
    pub fn from_safe_storage_password(password: &str) -> Self {
        let mut key = [0u8; KEY_LEN];
        pbkdf2::pbkdf2_hmac::<sha1::Sha1>(
            password.as_bytes(),
            PBKDF2_SALT,
            PBKDF2_ITERATIONS,
            &mut key,
        );
        Self {
            key: Zeroizing::new(key),
        }
    }

    /// 解密一个 `v10` 密文。
    fn decrypt_v10(&self, blob: &[u8]) -> Result<Secret, ChromeVaultError> {
        let body = &blob[PREFIX_V10.len()..];
        if body.is_empty() {
            // Chrome 存"空密码"时确实可能只留前缀。
            return Ok(Secret::new(String::new()));
        }
        if body.len() % 16 != 0 {
            return Err(ChromeVaultError::BadLength(body.len()));
        }

        let mut buf = body.to_vec();
        let plain = Aes128CbcDec::new(&(*self.key).into(), &IV.into())
            .decrypt_padded_mut::<Pkcs7>(&mut buf)
            .map_err(|_| ChromeVaultError::Decrypt)?;

        // lossy 而非严格 UTF-8：Chrome 偶尔存入非 UTF-8 的历史数据，
        // 整条丢弃不如保留可读部分（用户能自己判断）。
        let s = String::from_utf8_lossy(plain).into_owned();
        Ok(Secret::new(s))
    }

    /// 加密回 `v10` 密文。**仅供测试与自检**，生产路径不需要写回 Chrome。
    #[cfg(test)]
    fn encrypt_v10(&self, plain: &str) -> Vec<u8> {
        let mut buf = plain.as_bytes().to_vec();
        // PKCS7 恒补：明文即使正好整块，也要再加一整块（否则解不出原始长度）
        let n = (plain.len() / 16 + 1) * 16;
        buf.resize(n, 0);
        let ct = Aes128CbcEnc::new(&(*self.key).into(), &IV.into())
            .encrypt_padded_mut::<Pkcs7>(&mut buf, plain.len())
            .expect("缓冲区已按块对齐");
        let mut out = PREFIX_V10.to_vec();
        out.extend_from_slice(ct);
        out
    }
}

/// 解密一条 `Login Data` 里的 `password_value`。
///
/// 调用方负责先确认空间非无痕（开发文档 D3 / `EphemeralForbidden`）。
pub fn decrypt_password(blob: &[u8], key: &ChromeKey) -> Result<Secret, ChromeVaultError> {
    match scheme_of(blob) {
        Some(ChromeScheme::V10) => key.decrypt_v10(blob),
        Some(ChromeScheme::V20) => Err(ChromeVaultError::AppBoundEncryption),
        None => Err(ChromeVaultError::UnknownScheme(
            blob.iter().take(3).copied().collect::<Vec<_>>(),
        )),
    }
}

/// 导入期的错误。刻意与运行时 `VaultError` 分开：
/// 这一组只在"从外部数据源导入"时出现，措辞要能直接指导用户。
#[derive(Debug, thiserror::Error)]
pub enum ChromeVaultError {
    #[error("密文长度 {0} 不是 AES 块（16 字节）的整数倍，文件可能已损坏")]
    BadLength(usize),
    #[error("解密失败：密钥与密文不匹配（钥匙串口令可能属于另一个 Chrome 用户或已更换）")]
    Decrypt,
    #[error("检测到 v20（App-Bound Encryption）：该方案密钥与会话绑定，无法直接解密。需要走 Chrome 自身的导出/同步通道")]
    AppBoundEncryption,
    #[error("未知的密文前缀 {0:?}：Chrome 可能改用了新的加密方案")]
    UnknownScheme(Vec<u8>),
}

#[cfg(test)]
mod tests {
    use super::*;

    const PW: &str = "correct horse battery staple";

    #[test]
    fn 前缀识别() {
        assert_eq!(scheme_of(b"v10\x00\x01"), Some(ChromeScheme::V10));
        assert_eq!(scheme_of(b"v20\x00\x01"), Some(ChromeScheme::V20));
        assert_eq!(scheme_of(b"v11\x00"), None);
        assert_eq!(scheme_of(b""), None);
    }

    #[test]
    fn 往返解密() {
        let key = ChromeKey::from_safe_storage_password(PW);
        for plain in [
            "",
            "a",
            "123456789012345",
            "十六个字符的密码啊",
            "p@ssw0rd!",
        ] {
            let blob = key.encrypt_v10(plain);
            let got = decrypt_password(&blob, &key).expect("应能解密");
            assert_eq!(got.expose(), plain, "往返不一致：{plain}");
        }
    }

    #[test]
    fn 密文长度等于一个块加前缀() {
        // 实测样本：19 字节 = 3 字节前缀 + 16 字节密文（PKCS7 补到 16）
        let key = ChromeKey::from_safe_storage_password(PW);
        assert_eq!(key.encrypt_v10("short").len(), 19);
    }

    #[test]
    fn 错误密钥必须解密失败而不是静默出乱码() {
        let k1 = ChromeKey::from_safe_storage_password("key-one");
        let k2 = ChromeKey::from_safe_storage_password("key-two");
        let blob = k1.encrypt_v10("secret");
        // PKCS7 校验会让绝大多数错误密钥直接失败；万一碰上合法填充，
        // 解出的也必须是乱码而非原文。两种都算"密钥不对"，但绝不等于原文。
        match decrypt_password(&blob, &k2) {
            Err(ChromeVaultError::Decrypt) => {}
            Ok(s) => assert_ne!(s.expose(), "secret", "错误密钥竟解出原文"),
            Err(e) => panic!("意外的错误类型：{e}"),
        }
    }

    #[test]
    fn v20_必须被拒绝() {
        let key = ChromeKey::from_safe_storage_password(PW);
        let mut blob = b"v20".to_vec();
        blob.extend_from_slice(&[0u8; 32]);
        assert!(matches!(
            decrypt_password(&blob, &key),
            Err(ChromeVaultError::AppBoundEncryption)
        ));
    }

    #[test]
    fn 非法块长被拒绝() {
        let key = ChromeKey::from_safe_storage_password(PW);
        let mut blob = b"v10".to_vec();
        blob.extend_from_slice(&[0u8; 17]);
        assert!(matches!(
            decrypt_password(&blob, &key),
            Err(ChromeVaultError::BadLength(17))
        ));
    }
}
