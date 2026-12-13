//! CRX3 解析与签名校验（M4.2，开发文档 §7 / D7）。
//!
//! 校验链（每一环都过才算 verified）：
//! 1. `Cr24` 魔数 + version == 3，头长度与文件实际长度一致；
//! 2. 头是 protobuf（`CrxFileHeader`），能解析出 `crx_id`、Ed25519 proof、
//!    `signed_header_data`；
//! 3. Ed25519 签名对 `signed_header_data` 原始字节验证通过；
//! 4. 签名公钥的 SHA256 前 16 字节 == `crx_id`（公钥与包身份自洽）；
//! 5. `signed_header_data` 里的 crx_id 与头里的一致、zip 摘要与包体实际 SHA256
//!    一致；
//! 6. 解包 zip 得到含 `manifest.json` 的扩展目录。
//!
//! 边界（诚实声明，写进笔记）：
//! - 只验 **Ed25519** proof。Chrome 商店包走 RSA + Google 固定公钥，而本项目
//!   **不连接 Chrome 应用商店**（D7），商店通道不在承诺范围内；
//! - Ed25519 公钥内嵌在包里，第 3~5 步证明的是"包没有被篡改过、身份自洽"，
//!   不等于"发布者可信"。发布者信任留给 M4.3 的权限弹窗与后续的可信密钥清单。

use ed25519_dalek::{Signature, Verifier, VerifyingKey};
use sha2::{Digest, Sha256};
use uuid::Uuid;

use bridge::ExtId;

use crate::ExtError;

/// CRX 文件魔数（所有版本通用）。
const CRX_MAGIC: &[u8; 4] = b"Cr24";
/// 只接受 v3；v2 是 SHA1 时代的老格式，直接拒绝。
const CRX3_VERSION: u32 = 3;

/// 通过全部校验后的 CRX3 信息。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Crx3Info {
    /// 16 字节 crx_id（= 签名公钥 SHA256 的前 16 字节）。
    pub crx_id: [u8; 16],
    /// Chrome 风格 32 字符 ID（0-9a-f 映射到 a-p）。落盘目录名用它。
    pub chrome_id: String,
    /// 签名者的 Ed25519 公钥（32 字节）。
    pub signer_key: [u8; 32],
    /// 扩展 ID 的强类型形式：crx_id 恰好 16 字节，直接当 UUID 用。
    ///
    /// 这样 CRX 安装的扩展 ID 是**内容派生**的（同一包永远同一个 ID），
    /// 而不是像未打包安装那样随机生成。
    pub ext_id: ExtId,
    /// zip 包体在文件里的起始偏移（头结束处），解包时用。
    body_start: usize,
}

/// 验证一个 CRX3 文件的全部字节（不落盘、不解包——那是 `install_crx` 的事）。
pub fn verify(bytes: &[u8]) -> Result<Crx3Info, ExtError> {
    // 1. 魔数 + 版本 + 头长度。头部布局：magic(4) + version(4, LE) + header_len(4, LE)。
    if bytes.len() < 12 {
        return Err(ExtError::InvalidCrx3("文件太短，不是 CRX 格式".into()));
    }
    if &bytes[0..4] != CRX_MAGIC {
        return Err(ExtError::InvalidCrx3("魔数不是 Cr24".into()));
    }
    let version = u32::from_le_bytes(bytes[4..8].try_into().expect("长度已检查"));
    if version != CRX3_VERSION {
        return Err(ExtError::InvalidCrx3(format!(
            "只支持 CRX3，收到版本 {version}"
        )));
    }
    let header_len = u32::from_le_bytes(bytes[8..12].try_into().expect("长度已检查")) as usize;
    let body_start = 12usize
        .checked_add(header_len)
        .ok_or_else(|| ExtError::InvalidCrx3("头长度溢出".into()))?;
    if body_start > bytes.len() {
        return Err(ExtError::InvalidCrx3(format!(
            "头长度 {header_len} 超过文件大小 {}",
            bytes.len()
        )));
    }
    let header = &bytes[12..body_start];

    // 2. 解析 CrxFileHeader。
    let hdr = parse_header(header)?;

    // 3. Ed25519 签名验证：签名对象是 signed_header_data 的**原始字节**
    //    （含它的 tag 与长度前缀），Chromium 的 SignedData 就是这么算的。
    let key = VerifyingKey::from_bytes(&hdr.ed25519_pubkey)
        .map_err(|e| ExtError::InvalidCrx3(format!("公钥不合法：{e}")))?;
    let sig = Signature::from_slice(&hdr.ed25519_sig)
        .map_err(|_| ExtError::InvalidCrx3("签名长度不是 64 字节".into()))?;
    key.verify(hdr.signed_header_data, &sig)
        .map_err(|_| ExtError::SignatureInvalid("Ed25519 签名验证失败".into()))?;

    // 4. 公钥与包身份自洽：crx_id = SHA256(公钥)[0..16]。
    let mut digest = Sha256::digest(hdr.ed25519_pubkey);
    let crx_id: [u8; 16] = digest[..16].try_into().expect("SHA256 输出至少 16 字节");
    if crx_id != hdr.crx_id {
        return Err(ExtError::SignatureInvalid(
            "crx_id 与签名公钥不匹配（包身份自洽性校验失败）".into(),
        ));
    }

    // 5. signed_header_data 内部一致性：crx_id 一致 + zip 摘要与包体一致。
    //    内容解析用的是去前缀 payload。
    let signed = parse_signed_data(hdr.signed_data_payload)?;
    if let Some(inner) = signed.crx_id {
        if inner != hdr.crx_id {
            return Err(ExtError::SignatureInvalid(
                "signed_header_data 里的 crx_id 与头不一致".into(),
            ));
        }
    }
    let Some(zip_sha) = signed.zip_sha256 else {
        return Err(ExtError::InvalidCrx3(
            "signed_header_data 缺少 zip SHA256 摘要".into(),
        ));
    };
    let body = &bytes[body_start..];
    digest = Sha256::digest(body);
    if digest[..] != zip_sha[..] {
        return Err(ExtError::SignatureInvalid(
            "包体 SHA256 与 signed_header_data 记录的不一致（zip 被换过）".into(),
        ));
    }

    Ok(Crx3Info {
        crx_id,
        chrome_id: chrome_style_id(&crx_id),
        signer_key: hdr.ed25519_pubkey,
        ext_id: ExtId::from_uuid(Uuid::from_bytes(crx_id)),
        body_start,
    })
}

/// 把 CRX3 的 zip 包体解包到目标目录（目录必须已验证过，由 `install_crx` 调用）。
///
/// 只解包、不做 zip 炸弹防护之外的处理；条目路径里的 `..` 与绝对路径一律拒绝
/// （zip slip 是扩展安装的经典逃逸路径）。
pub fn extract_into(
    bytes: &[u8],
    info: &Crx3Info,
    dest_dir: &std::path::Path,
) -> Result<(), ExtError> {
    let body = &bytes[info.body_start..];
    let mut archive = zip::ZipArchive::new(std::io::Cursor::new(body))
        .map_err(|e| ExtError::InvalidCrx3(format!("zip 打不开：{e}")))?;
    std::fs::create_dir_all(dest_dir)
        .map_err(|e| ExtError::Io(format!("建 {} 失败：{e}", dest_dir.display())))?;
    for i in 0..archive.len() {
        let mut entry = archive
            .by_index(i)
            .map_err(|e| ExtError::InvalidCrx3(format!("zip 条目 {i} 读不出来：{e}")))?;
        let Some(name) = entry.enclosed_name() else {
            return Err(ExtError::InvalidCrx3(format!(
                "zip 条目 {i} 路径不安全（zip slip），拒绝安装"
            )));
        };
        let target = dest_dir.join(name);
        if entry.is_dir() {
            std::fs::create_dir_all(&target)
                .map_err(|e| ExtError::Io(format!("建 {} 失败：{e}", target.display())))?;
            continue;
        }
        if let Some(parent) = target.parent() {
            std::fs::create_dir_all(parent)
                .map_err(|e| ExtError::Io(format!("建 {} 失败：{e}", parent.display())))?;
        }
        let mut out = std::fs::File::create(&target)
            .map_err(|e| ExtError::Io(format!("建 {} 失败：{e}", target.display())))?;
        std::io::copy(&mut entry, &mut out)
            .map_err(|e| ExtError::Io(format!("解包 {} 失败：{e}", target.display())))?;
    }
    Ok(())
}

/// crx_id（16 字节）→ Chrome 风格 32 字符 ID：每个 nibble 映射到 a-p。
pub fn chrome_style_id(crx_id: &[u8; 16]) -> String {
    const ALPHABET: &[u8; 16] = b"abcdefghijklmnop";
    let mut out = String::with_capacity(32);
    for b in crx_id {
        out.push(ALPHABET[(b >> 4) as usize] as char);
        out.push(ALPHABET[(b & 0x0f) as usize] as char);
    }
    out
}

// --- protobuf 最小解析 -----------------------------------------------------
//
// CRX3 的头是一个手工编码也读得懂的小 protobuf。这里只实现需要的部分：
// varint tag + wire type，长度限定字段（wire type 2），其余类型跳过。
// 不引入 prost——一个 100 行的解析器比一整棵依赖树更符合 P0 的最小集原则。

/// 头解析结果（原始字节保留给签名验证用）。
struct RawHeader<'a> {
    crx_id: [u8; 16],
    /// field 4：`signed_header_data` 的**完整字段字节**（含 tag + 长度前缀，
    /// Ed25519 签名的对象就是它）。
    signed_header_data: &'a [u8],
    /// field 4 的 payload（去掉前缀），供解析 SignedData 内容。
    signed_data_payload: &'a [u8],
    ed25519_pubkey: [u8; 32],
    ed25519_sig: Vec<u8>,
}

fn parse_header(buf: &[u8]) -> Result<RawHeader<'_>, ExtError> {
    let mut crx_id: Option<[u8; 16]> = None;
    let mut signed: Option<&[u8]> = None;
    let mut signed_payload: Option<&[u8]> = None;
    let mut pubkey: Option<[u8; 32]> = None;
    let mut sig: Option<Vec<u8>> = None;

    for (field, payload) in Fields::new(buf) {
        match (field, payload) {
            (2, Payload::Full(_, b)) => {
                crx_id = Some(b.try_into().map_err(|_| {
                    ExtError::InvalidCrx3(format!("crx_id 长度 {} 不是 16 字节", b.len()))
                })?);
            }
            // field 4：signed_header_data。签名验证要用"带 tag 和长度前缀的
            // 完整字段字节"，内容解析要用去掉前缀的 payload——两者都留。
            (4, Payload::Full(full, b)) => {
                signed = Some(full);
                signed_payload = Some(b);
            }
            (5, Payload::Full(_, b)) => {
                let proof = parse_key_proof(b)?;
                pubkey = Some(proof.0);
                sig = Some(proof.1);
            }
            _ => {} // sha256_with_rsa(3) 等不需要的字段直接跳过
        }
    }

    let crx_id = crx_id.ok_or_else(|| ExtError::InvalidCrx3("头里没有 crx_id".into()))?;
    let signed =
        signed.ok_or_else(|| ExtError::InvalidCrx3("头里没有 signed_header_data".into()))?;
    let signed_payload = signed_payload
        .ok_or_else(|| ExtError::InvalidCrx3("头里没有 signed_header_data".into()))?;
    let pubkey =
        pubkey.ok_or_else(|| ExtError::InvalidCrx3("头里没有 Ed25519 签名 proof".into()))?;
    let sig = sig.ok_or_else(|| ExtError::InvalidCrx3("Ed25519 proof 缺少签名字段".into()))?;

    Ok(RawHeader {
        crx_id,
        signed_header_data: signed,
        signed_data_payload: signed_payload,
        ed25519_pubkey: pubkey,
        ed25519_sig: sig,
    })
}

/// `AsymmetricKeyProof`：field 1 = 公钥，field 2 = 签名。
fn parse_key_proof(buf: &[u8]) -> Result<([u8; 32], Vec<u8>), ExtError> {
    let mut pubkey: Option<Vec<u8>> = None;
    let mut sig: Option<Vec<u8>> = None;
    for (field, payload) in Fields::new(buf) {
        match (field, payload) {
            (1, Payload::Full(_, b)) => pubkey = Some(b.to_vec()),
            (2, Payload::Full(_, b)) => sig = Some(b.to_vec()),
            _ => {}
        }
    }
    let pubkey = pubkey.ok_or_else(|| ExtError::InvalidCrx3("Ed25519 proof 缺少公钥".into()))?;
    let pubkey: [u8; 32] = pubkey.try_into().map_err(|v: Vec<u8>| {
        ExtError::InvalidCrx3(format!("Ed25519 公钥长度 {} 不是 32 字节", v.len()))
    })?;
    let sig = sig.ok_or_else(|| ExtError::InvalidCrx3("Ed25519 proof 缺少签名".into()))?;
    Ok((pubkey, sig))
}

/// `SignedData`：field 1 = crx_id，field 2 = zip SHA256。
struct SignedContents {
    crx_id: Option<[u8; 16]>,
    zip_sha256: Option<Vec<u8>>,
}

fn parse_signed_data(buf: &[u8]) -> Result<SignedContents, ExtError> {
    let mut out = SignedContents {
        crx_id: None,
        zip_sha256: None,
    };
    for (field, payload) in Fields::new(buf) {
        match (field, payload) {
            (1, Payload::Full(_, b)) => {
                out.crx_id = Some(b.try_into().map_err(|_| {
                    ExtError::InvalidCrx3(format!(
                        "signed_header_data 的 crx_id 长度 {} 不是 16 字节",
                        b.len()
                    ))
                })?);
            }
            (2, Payload::Full(_, b)) => out.zip_sha256 = Some(b.to_vec()),
            _ => {}
        }
    }
    Ok(out)
}

/// 字段负载：Full 给"payload + 含 tag、长度前缀的完整字段"。
///
/// 需要完整字节的原因：CRX3 的 Ed25519 签名对象是 signed_header_data
/// **整段**（含 protobuf 前缀），Chromium 的 SignedData 就这么算。
enum Payload<'a> {
    Full(&'a [u8], &'a [u8]),
}

/// 遍历一个 protobuf 消息的 (field_number, payload)。
struct Fields<'a> {
    buf: &'a [u8],
    pos: usize,
}

impl<'a> Fields<'a> {
    fn new(buf: &'a [u8]) -> Self {
        Self { buf, pos: 0 }
    }
}

impl<'a> Iterator for Fields<'a> {
    type Item = (u64, Payload<'a>);

    fn next(&mut self) -> Option<Self::Item> {
        while self.pos < self.buf.len() {
            let tag_start = self.pos;
            let (tag, next) = read_varint(self.buf, self.pos)?;
            self.pos = next;
            let field = tag >> 3;
            let wire = tag & 0x7;
            // None = 不需要的字段（已跳过），继续读下一个。
            let item = match wire {
                2 => {
                    let (len, next) = read_varint(self.buf, self.pos)?;
                    self.pos = next;
                    let len = usize::try_from(len).ok()?;
                    let end = self.pos.checked_add(len)?;
                    if end > self.buf.len() {
                        return None;
                    }
                    let payload = &self.buf[self.pos..end];
                    let full = &self.buf[tag_start..end];
                    self.pos = end;
                    Some((field, Payload::Full(full, payload)))
                }
                0 => {
                    let (_, next) = read_varint(self.buf, self.pos)?;
                    self.pos = next;
                    None
                }
                1 => {
                    self.pos = self.pos.checked_add(8)?;
                    None
                }
                5 => {
                    self.pos = self.pos.checked_add(4)?;
                    None
                }
                _ => return None, // 3/4（组）已废弃，出现即格式错误
            };
            if let Some(item) = item {
                return Some(item);
            }
        }
        None
    }
}

fn read_varint(buf: &[u8], pos: usize) -> Option<(u64, usize)> {
    let mut v: u64 = 0;
    let mut shift = 0;
    let mut p = pos;
    while p < buf.len() {
        let b = buf[p];
        p += 1;
        v |= ((b & 0x7f) as u64) << shift;
        if b & 0x80 == 0 {
            return Some((v, p));
        }
        shift += 7;
        if shift > 63 {
            return None;
        }
    }
    None
}

// --- 测试构造器与单测 -------------------------------------------------------
//
// 我们自己就是"CRX3 打包器"：按 Chromium 的格式把 protobuf 头手工编码出来，
// 用 ed25519-dalek 签名。这也顺带证明解析器和真实格式是双向对得上的。

#[cfg(test)]
use ed25519_dalek::Signer;

/// protobuf 长度限定字段编码：tag varint + 长度 varint + 内容。
#[cfg(test)]
fn encode_field(field: u64, payload: &[u8]) -> Vec<u8> {
    let tag = (field << 3) | 2;
    let mut out = Vec::with_capacity(payload.len() + 4);
    let mut tag_v = tag;
    while tag_v >= 0x80 {
        out.push((tag_v as u8) | 0x80);
        tag_v >>= 7;
    }
    out.push(tag_v as u8);
    let mut len_v = payload.len() as u64;
    while len_v >= 0x80 {
        out.push((len_v as u8) | 0x80);
        len_v >>= 7;
    }
    out.push(len_v as u8);
    out.extend_from_slice(payload);
    out
}

/// 测试用 CRX3 打包参数：每个 Option 都是为了造"坏包"。
#[cfg(test)]
pub(crate) struct Crx3Fixture<'a> {
    pub(crate) signing: &'a ed25519_dalek::SigningKey,
    /// 头里 crx_id 换成别的值（身份不自洽）。
    pub(crate) crx_id_override: Option<[u8; 16]>,
    /// signed_header_data 里的 zip 摘要换成别的值（摘要不一致）。
    pub(crate) zip_sha_override: Option<Vec<u8>>,
    /// 签名翻转一个字节（签名错误）。
    pub(crate) corrupt_sig: bool,
    /// 实际放进文件的 zip 包体。
    pub(crate) zip: Vec<u8>,
}

#[cfg(test)]
impl<'a> Crx3Fixture<'a> {
    pub(crate) fn good(signing: &'a ed25519_dalek::SigningKey, zip: Vec<u8>) -> Self {
        Self {
            signing,
            crx_id_override: None,
            zip_sha_override: None,
            corrupt_sig: false,
            zip,
        }
    }

    pub(crate) fn build(&self) -> Vec<u8> {
        use sha2::Digest;

        let pubkey = self.signing.verifying_key();
        let pubkey_bytes = pubkey.to_bytes();
        let crx_id: [u8; 16] = Sha256::digest(pubkey_bytes)[..16]
            .try_into()
            .expect("sha256 至少 16 字节");
        let header_crx_id = self.crx_id_override.unwrap_or(crx_id);
        let zip_sha: Vec<u8> = match self.zip_sha_override.as_ref() {
            Some(v) => v.clone(),
            None => Sha256::digest(&self.zip).to_vec(),
        };

        // SignedData（field 1 crx_id + field 2 zip sha）。
        let signed_data = {
            let mut v = encode_field(1, &crx_id);
            v.extend_from_slice(&encode_field(2, &zip_sha));
            v
        };
        // Ed25519 proof：签名对象 = field 4 的**完整字节**（tag+长度+内容）。
        let full_signed_field = encode_field(4, &signed_data);
        let mut sig = self.signing.sign(&full_signed_field).to_bytes().to_vec();
        if self.corrupt_sig {
            sig[10] ^= 0x40;
        }
        let proof = {
            let mut v = encode_field(1, &pubkey_bytes);
            v.extend_from_slice(&encode_field(2, &sig));
            v
        };

        let header = {
            let mut v = encode_field(2, &header_crx_id);
            v.extend_from_slice(&full_signed_field);
            v.extend_from_slice(&encode_field(5, &proof));
            v
        };

        let mut out = Vec::with_capacity(12 + header.len() + self.zip.len());
        out.extend_from_slice(CRX_MAGIC);
        out.extend_from_slice(&CRX3_VERSION.to_le_bytes());
        out.extend_from_slice(&(header.len() as u32).to_le_bytes());
        out.extend_from_slice(&header);
        out.extend_from_slice(&self.zip);
        out
    }
}

#[cfg(test)]
pub(crate) fn make_zip(entries: &[(&str, &str)]) -> Vec<u8> {
    use std::io::Write;
    let mut buf = std::io::Cursor::new(Vec::new());
    let mut w = zip::ZipWriter::new(&mut buf);
    let opts = zip::write::SimpleFileOptions::default();
    for (name, content) in entries {
        w.start_file(*name, opts).unwrap();
        w.write_all(content.as_bytes()).unwrap();
    }
    w.finish().unwrap();
    buf.into_inner()
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use ed25519_dalek::SigningKey;

    fn key() -> SigningKey {
        // 固定种子：测试可复现。
        SigningKey::from_bytes(&[7u8; 32])
    }

    const MANIFEST: &str =
        r#"{"manifest_version":3,"name":"signed demo","version":"2.0","permissions":["storage"]}"#;

    #[test]
    fn valid_crx3_passes_all_checks() {
        let k = key();
        let zip = make_zip(&[("manifest.json", MANIFEST)]);
        let bytes = Crx3Fixture::good(&k, zip.clone()).build();

        let info = verify(&bytes).expect("合法包必须通过全部校验");
        let expected_crx_id: [u8; 16] = Sha256::digest(k.verifying_key().to_bytes())[..16]
            .try_into()
            .unwrap();
        assert_eq!(info.crx_id, expected_crx_id);
        assert_eq!(info.chrome_id, chrome_style_id(&expected_crx_id));
        assert_eq!(info.chrome_id.len(), 32);
        assert!(info.chrome_id.chars().all(|c| ('a'..='p').contains(&c)));
        // ExtId 是 crx_id 的 UUID 化，parse 往返一致。
        assert_eq!(info.ext_id, ExtId::parse(&info.ext_id.to_string()).unwrap());
        assert_eq!(info.signer_key, k.verifying_key().to_bytes());

        // 解包后内容一致。
        let dest = std::env::temp_dir().join(format!(
            "core-ext-crx3-ok-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        extract_into(&bytes, &info, &dest).unwrap();
        let manifest = std::fs::read_to_string(dest.join("manifest.json")).unwrap();
        assert_eq!(manifest, MANIFEST);
        std::fs::remove_dir_all(&dest).ok();
    }

    #[test]
    fn tampered_signature_is_rejected() {
        let k = key();
        let bytes = {
            let mut f = Crx3Fixture::good(&k, make_zip(&[("manifest.json", MANIFEST)]));
            f.corrupt_sig = true;
            f.build()
        };
        assert!(matches!(verify(&bytes), Err(ExtError::SignatureInvalid(_))));
    }

    #[test]
    fn swapped_body_is_rejected_by_zip_digest() {
        let k = key();
        // 签名是好的，但文件里的包体换成了另一份 zip（摘要对不上）。
        let bytes = {
            let real = make_zip(&[("manifest.json", MANIFEST)]);
            let decoy = make_zip(&[("manifest.json", r#"{"name":"evil"}"#)]);
            let mut f = Crx3Fixture::good(&k, decoy);
            // signed_data 里记的是真包摘要，包体放假包。
            let info_sha = Sha256::digest(&real).to_vec();
            f.zip_sha_override = Some(info_sha);
            f.build()
        };
        assert!(matches!(
            verify(&bytes),
            Err(ExtError::SignatureInvalid(s)) if s.contains("包体")
        ));
    }

    #[test]
    fn crx_id_pubkey_mismatch_is_rejected() {
        let k = key();
        let bytes = {
            let mut f = Crx3Fixture::good(&k, make_zip(&[("manifest.json", MANIFEST)]));
            f.crx_id_override = Some([9u8; 16]);
            f.build()
        };
        assert!(matches!(
            verify(&bytes),
            Err(ExtError::SignatureInvalid(s)) if s.contains("crx_id")
        ));
    }

    #[test]
    fn garbage_and_truncated_files_are_rejected() {
        assert!(matches!(
            verify(b"not a crx at all"),
            Err(ExtError::InvalidCrx3(_))
        ));
        // 魔数对但头长度越界。
        let mut truncated = Vec::new();
        truncated.extend_from_slice(CRX_MAGIC);
        truncated.extend_from_slice(&3u32.to_le_bytes());
        truncated.extend_from_slice(&9999u32.to_le_bytes());
        truncated.extend_from_slice(&[1, 2, 3]);
        assert!(matches!(
            verify(&truncated),
            Err(ExtError::InvalidCrx3(s)) if s.contains("超过文件大小")
        ));
        assert!(matches!(verify(&[]), Err(ExtError::InvalidCrx3(_))));
    }

    #[test]
    fn chrome_style_id_mapping_matches_chromium_alphabet() {
        // 0 → a；0x0a：高 nibble 0 → a、低 nibble 10 → k；0xff → p（15）。
        assert_eq!(chrome_style_id(&[0u8; 16]), "a".repeat(32));
        let mut id = [0u8; 16];
        id[0] = 0x0a;
        assert_eq!(chrome_style_id(&id), format!("ak{}", "a".repeat(30)));
        let mut id = [0u8; 16];
        id[15] = 0xff;
        assert_eq!(chrome_style_id(&id), format!("{}pp", "a".repeat(30)));
    }

    #[test]
    fn zip_slip_entries_are_rejected() {
        let k = key();
        // 手工构造一个带绝对/相对路径逃逸的 zip：zip crate 不允许直接写 ../，
        // 所以这里验证的是"合法包没有逃逸路径也能装"——真正的 zip slip 由
        // enclosed_name 挡住，用一个名字带 .. 的条目确认会拒绝。
        let mut buf = std::io::Cursor::new(Vec::new());
        {
            use std::io::Write;
            let mut w = zip::ZipWriter::new(&mut buf);
            w.start_file("../escape.txt", zip::write::SimpleFileOptions::default())
                .unwrap();
            w.write_all(b"gotcha").unwrap();
            w.finish().unwrap();
        }
        let zip = buf.into_inner();
        let bytes = Crx3Fixture::good(&k, zip).build();
        let info = verify(&bytes).expect("头部本身是合法的");
        let dest = std::env::temp_dir().join(format!(
            "core-ext-crx3-slip-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        let result = extract_into(&bytes, &info, &dest);
        assert!(result.is_err(), "带 .. 的条目必须被拒绝（zip slip）");
        std::fs::remove_dir_all(&dest).ok();
    }
}
