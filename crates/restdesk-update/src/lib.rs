//! 签名更新元数据：Ed25519 验证发布信息与制品哈希。
//!
//! 参照 RustDesk 的更新元数据方案：Release 同时发布独立的元数据 JSON 与 `.sig`
//! 签名文件，客户端先验签再解析元数据，只信任其中经过签名的下载地址、大小与
//! SHA256。签发工具复用同一份校验逻辑，避免发布端与客户端规则不一致。

use base64::{Engine as _, engine::general_purpose::STANDARD};
use ed25519_dalek::{Signature, Signer, SigningKey, VerifyingKey};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet};
use std::fs::File;
use std::io::Read;
use std::path::{Path, PathBuf};

/// 更新元数据中的应用标识。
pub const APP_NAME: &str = "rustdesklocal";
/// 更新元数据中的包标识。
pub const PACKAGE_ID: &str = "rustdesklocal";
/// 元数据格式版本。
pub const METADATA_SCHEMA_VERSION: u32 = 1;
/// 签名文件格式版本。
pub const SIGNATURE_SCHEMA_VERSION: u32 = 1;
/// 签名算法标识。
pub const SIGNATURE_ALGORITHM: &str = "ed25519";
/// 当前受信任的更新签名密钥标识。
pub const SIGNATURE_KEY_ID: &str = "2026-ed25519-main";
/// 签名上下文前缀，避免签名被挪作其他用途。
pub const SIGNATURE_CONTEXT: &[u8] = b"RustDeskLocal update metadata v1\n";
/// Release 中更新元数据文件名。
pub const UPDATE_METADATA_FILE: &str = "rustdesklocal-update.json";
/// Release 中独立签名文件名。
pub const UPDATE_SIGNATURE_FILE: &str = "rustdesklocal-update.json.sig";
/// 更新签名种子环境变量（32 字节规范 Base64）。
pub const UPDATE_SEED_ENV: &str = "RUSTDESK_UPDATE_ED25519_SEED";
/// 发布资产基础地址。
pub const RELEASE_BASE_URL: &str = "https://github.com/bebestmaple/rustdesklocal/releases/download";

/// 内嵌的更新验签公钥；发布签名种子必须派生自同一密钥。
pub const TRUSTED_UPDATE_PUBLIC_KEY: [u8; 32] = [
    221, 236, 117, 70, 239, 102, 245, 72, 181, 189, 98, 52, 22, 195, 157, 116, 182, 230, 93, 86,
    241, 106, 121, 129, 1, 93, 254, 108, 168, 139, 66, 29,
];

/// 更新相关错误统一为可读字符串，供界面与命令行直接展示。
pub type UpdateResult<T> = Result<T, String>;

/// 更新元数据文档。
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct UpdateMetadata {
    pub schema_version: u32,
    pub app: String,
    pub package_id: String,
    pub version: String,
    pub release_id: String,
    pub published_at: String,
    pub signature_key_id: String,
    pub artifacts: Vec<UpdateArtifact>,
}

/// 单个平台/架构/格式的发布制品。
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct UpdateArtifact {
    pub platform: String,
    pub arch: String,
    pub format: String,
    pub url: String,
    pub file_name: String,
    pub size: u64,
    pub sha256: String,
}

/// 独立签名文件。
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct UpdateSignature {
    pub schema_version: u32,
    pub algorithm: String,
    pub key_id: String,
    pub signature: String,
}

/// 制品查询条件。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ArtifactQuery<'a> {
    pub platform: &'a str,
    pub arch: &'a str,
    pub format: &'a str,
}

/// 当前项目唯一的 Windows x64 可执行文件制品查询条件。
pub const WINDOWS_X64_EXE: ArtifactQuery<'static> = ArtifactQuery {
    platform: "windows",
    arch: "x86_64",
    format: "exe",
};

/// 发布端期望的版本、标签与制品地址前缀。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct VerificationRequirements<'a> {
    pub expected_version: &'a str,
    pub expected_release_id: &'a str,
    pub expected_artifact_url_prefix: &'a str,
    pub artifact: ArtifactQuery<'a>,
}

/// 验签并校验元数据后得到的可信制品信息。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VerifiedUpdateArtifact {
    pub version: String,
    pub url: String,
    pub file_name: String,
    pub size: u64,
    pub sha256: String,
}

/// 验签后的完整元数据与当前平台选中的制品。
#[derive(Debug, Clone)]
pub struct VerifiedUpdateDocument {
    pub metadata: UpdateMetadata,
    pub artifact: VerifiedUpdateArtifact,
}

/// 将值序列化为键顺序稳定的紧凑 JSON。
pub fn stable_json<T: Serialize>(value: &T) -> UpdateResult<Vec<u8>> {
    let value = serde_json::to_value(value).map_err(|e| format!("序列化 JSON 失败：{e}"))?;
    serde_json::to_vec(&value).map_err(|e| format!("序列化 JSON 失败：{e}"))
}

/// 生成标准 Base64 字符串。
pub fn encode_base64(bytes: &[u8]) -> String {
    STANDARD.encode(bytes)
}

/// 解码并要求长度与编码均规范，避免同一字节串存在多种签名表示。
pub fn decode_canonical_base64(
    value: &str,
    expected_len: usize,
    label: &str,
) -> UpdateResult<Vec<u8>> {
    let decoded = STANDARD
        .decode(value)
        .map_err(|e| format!("{label}不是有效的 Base64：{e}"))?;
    if decoded.len() != expected_len {
        return Err(format!(
            "{label}长度无效（期望 {expected_len} 字节，实际 {} 字节）",
            decoded.len()
        ));
    }
    if STANDARD.encode(&decoded) != value {
        return Err(format!("{label}必须使用规范 Base64 编码"));
    }
    Ok(decoded)
}

/// 从 32 字节种子构造 Ed25519 签名密钥。
pub fn signing_key_from_seed_base64(seed_b64: &str) -> UpdateResult<SigningKey> {
    let decoded = decode_canonical_base64(seed_b64, 32, "更新签名种子")?;
    let mut seed = [0u8; 32];
    seed.copy_from_slice(&decoded);
    Ok(SigningKey::from_bytes(&seed))
}

/// 导出签名密钥对应的 32 字节公钥。
pub fn public_key_bytes(signing_key: &SigningKey) -> [u8; 32] {
    signing_key.verifying_key().to_bytes()
}

/// 对原始元数据字节签名；返回值可直接序列化为 `.sig` 文件。
pub fn sign_metadata_bytes(metadata_bytes: &[u8], signing_key: &SigningKey) -> UpdateSignature {
    let mut signed_bytes = Vec::with_capacity(SIGNATURE_CONTEXT.len() + metadata_bytes.len());
    signed_bytes.extend_from_slice(SIGNATURE_CONTEXT);
    signed_bytes.extend_from_slice(metadata_bytes);
    let signature = signing_key.sign(&signed_bytes);
    UpdateSignature {
        schema_version: SIGNATURE_SCHEMA_VERSION,
        algorithm: SIGNATURE_ALGORITHM.to_string(),
        key_id: SIGNATURE_KEY_ID.to_string(),
        signature: STANDARD.encode(signature.to_bytes()),
    }
}

/// 计算字节数据的 SHA256 十六进制小写字符串。
pub fn sha256_bytes(data: &[u8]) -> String {
    let digest = Sha256::digest(data);
    let bytes: [u8; 32] = digest.into();
    sha256_hex(&bytes)
}

/// 流式计算文件 SHA256。
pub fn sha256_file(path: &Path) -> UpdateResult<String> {
    let mut file = File::open(path).map_err(|e| format!("读取文件失败 {}：{e}", path.display()))?;
    let mut hasher = Sha256::new();
    let mut buffer = [0u8; 64 * 1024];
    loop {
        let read = file
            .read(&mut buffer)
            .map_err(|e| format!("读取文件失败 {}：{e}", path.display()))?;
        if read == 0 {
            break;
        }
        hasher.update(&buffer[..read]);
    }
    let digest: [u8; 32] = hasher.finalize().into();
    Ok(sha256_hex(&digest))
}

fn sha256_hex(bytes: &[u8; 32]) -> String {
    let mut out = String::with_capacity(64);
    for b in bytes {
        use std::fmt::Write as _;
        let _ = write!(&mut out, "{b:02x}");
    }
    out
}

/// 拼出某个 Release 资产的固定下载地址。
pub fn release_artifact_url(release_base_url: &str, release_id: &str, file_name: &str) -> String {
    format!("{release_base_url}/{release_id}/{file_name}")
}

/// 校验发布资产基础地址：必须为无凭据、无查询串的 HTTPS 地址且不以 `/` 结尾。
pub fn validate_release_base_url(value: &str) -> UpdateResult<()> {
    if value.is_empty()
        || !value.is_ascii()
        || value.ends_with('/')
        || value.contains('\\')
        || value.contains('?')
        || value.contains('#')
        || value
            .chars()
            .any(|c| c.is_whitespace() || !c.is_ascii_graphic())
    {
        return Err(format!("非法的发布资产基础地址：{value}"));
    }
    let rest = value
        .strip_prefix("https://")
        .ok_or_else(|| "发布资产基础地址必须使用 HTTPS".to_string())?;
    let authority = rest.split('/').next().unwrap_or(rest);
    if authority.is_empty() || authority.contains('@') {
        return Err(format!("非法的发布资产基础地址：{value}"));
    }
    Ok(())
}

/// 校验版本号字符集（字母、数字与 `._+-`），避免进入下载文件名时携带路径字符。
pub fn validate_version(version: &str) -> UpdateResult<()> {
    if version.is_empty()
        || !version
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_' | '+'))
    {
        return Err(format!("非法的版本号：{version}"));
    }
    Ok(())
}

/// 校验 Release 标签与显示版本号的对应关系。
pub fn validate_release_id(release_id: &str, version: &str) -> UpdateResult<()> {
    validate_version(version)?;
    if release_id.is_empty()
        || !release_id.is_ascii()
        || release_id == "."
        || release_id == ".."
        || release_id.chars().any(|c| {
            c.is_whitespace() || !c.is_ascii_graphic() || matches!(c, '/' | '\\' | '?' | '%' | '#')
        })
    {
        return Err(format!("非法的 Release 标签：{release_id}"));
    }
    let core = release_id.strip_prefix('v').unwrap_or(release_id);
    let parts: Vec<&str> = core.split('.').collect();
    if parts.len() == 3
        && parts
            .iter()
            .all(|part| !part.is_empty() && part.chars().all(|c| c.is_ascii_digit()))
    {
        let mut numbers = [0u16; 3];
        for (slot, part) in numbers.iter_mut().zip(parts) {
            *slot = part
                .parse::<u16>()
                .map_err(|_| format!("非法的 Release 版本：{release_id}"))?;
        }
        if numbers.iter().all(|n| *n == 0) {
            return Err(format!("非法的 Release 版本：{release_id}"));
        }
        let display = format!("{}.{}.{}", numbers[0], numbers[1], numbers[2]);
        if display != version {
            return Err(format!(
                "Release 标签 {release_id} 对应版本 {display}，与元数据版本 {version} 不一致"
            ));
        }
    }
    Ok(())
}

/// 校验 RFC 3339 时间戳（包含真实日历日期与时区范围）。
pub fn validate_published_at(value: &str) -> UpdateResult<()> {
    let bytes = value.as_bytes();
    if bytes.len() < 20 || !value.is_ascii() {
        return Err("published_at 必须是 RFC 3339 时间戳".to_string());
    }
    let number = |range: std::ops::Range<usize>| -> Option<u32> {
        let slice = bytes.get(range)?;
        if slice.is_empty() || !slice.iter().all(|b| b.is_ascii_digit()) {
            return None;
        }
        std::str::from_utf8(slice).ok()?.parse::<u32>().ok()
    };
    if bytes[4] != b'-'
        || bytes[7] != b'-'
        || !matches!(bytes[10], b'T' | b't')
        || bytes[13] != b':'
        || bytes[16] != b':'
    {
        return Err("published_at 必须是 RFC 3339 时间戳".to_string());
    }
    let (Some(year), Some(month), Some(day), Some(hour), Some(minute), Some(second)) = (
        number(0..4),
        number(5..7),
        number(8..10),
        number(11..13),
        number(14..16),
        number(17..19),
    ) else {
        return Err("published_at 必须是 RFC 3339 时间戳".to_string());
    };
    if year == 0
        || !(1..=12).contains(&month)
        || day == 0
        || day > days_in_month(year, month)
        || hour > 23
        || minute > 59
        || second > 59
    {
        return Err("published_at 不是有效的日期时间".to_string());
    }
    let mut index = 19;
    if bytes.get(index) == Some(&b'.') {
        index += 1;
        let start = index;
        while index < bytes.len() && bytes[index].is_ascii_digit() {
            index += 1;
        }
        if index == start {
            return Err("published_at 小数秒格式无效".to_string());
        }
    }
    match bytes.get(index) {
        Some(b'Z' | b'z') => index += 1,
        Some(b'+' | b'-') => {
            if index + 6 > bytes.len() || bytes[index + 3] != b':' {
                return Err("published_at 时区格式无效".to_string());
            }
            let Some(tz_hour) = number(index + 1..index + 3) else {
                return Err("published_at 时区格式无效".to_string());
            };
            let Some(tz_minute) = number(index + 4..index + 6) else {
                return Err("published_at 时区格式无效".to_string());
            };
            if tz_hour > 23 || tz_minute > 59 {
                return Err("published_at 时区超出范围".to_string());
            }
            index += 6;
        }
        _ => return Err("published_at 缺少时区".to_string()),
    }
    if index != bytes.len() {
        return Err("published_at 包含多余内容".to_string());
    }
    Ok(())
}

fn days_in_month(year: u32, month: u32) -> u32 {
    match month {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 if year % 4 == 0 && (year % 100 != 0 || year % 400 == 0) => 29,
        2 => 28,
        _ => 0,
    }
}

/// 校验制品文件名只包含安全字符，禁止目录分隔与 `..`。
pub fn validate_artifact_file_name(file_name: &str) -> UpdateResult<()> {
    if file_name.is_empty()
        || file_name == "."
        || file_name == ".."
        || file_name.len() > 255
        || !file_name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'))
    {
        return Err(format!("非法的制品文件名：{file_name}"));
    }
    Ok(())
}

/// 校验小写十六进制 SHA256 摘要。
pub fn validate_sha256(value: &str) -> UpdateResult<()> {
    if value.len() != 64
        || !value
            .bytes()
            .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
    {
        return Err("制品 SHA256 必须是 64 位小写十六进制字符串".to_string());
    }
    Ok(())
}

fn validate_selector(artifact: &UpdateArtifact) -> UpdateResult<()> {
    for (label, value) in [
        ("platform", &artifact.platform),
        ("arch", &artifact.arch),
        ("format", &artifact.format),
    ] {
        if value.is_empty()
            || !value.is_ascii()
            || value.contains('/')
            || value.contains('\\')
            || value.chars().any(|c| !c.is_ascii_graphic())
        {
            return Err(format!("制品选择器 {label} 无效：{value}"));
        }
    }
    Ok(())
}

/// 从本地文件生成制品元数据条目。
pub fn artifact_from_path(
    platform: &str,
    arch: &str,
    format: &str,
    path: &Path,
    release_base_url: &str,
    release_id: &str,
) -> UpdateResult<UpdateArtifact> {
    validate_release_base_url(release_base_url)?;
    let file_name = path
        .file_name()
        .and_then(|name| name.to_str())
        .ok_or_else(|| format!("无法获取制品文件名：{}", path.display()))?
        .to_string();
    let metadata =
        std::fs::metadata(path).map_err(|e| format!("读取制品失败 {}：{e}", path.display()))?;
    if !metadata.is_file() {
        return Err(format!("制品不是普通文件：{}", path.display()));
    }
    if metadata.len() == 0 {
        return Err(format!("制品不能为空：{file_name}"));
    }
    let artifact = UpdateArtifact {
        platform: platform.to_string(),
        arch: arch.to_string(),
        format: format.to_string(),
        url: release_artifact_url(release_base_url, release_id, &file_name),
        file_name,
        size: metadata.len(),
        sha256: sha256_file(path)?,
    };
    validate_artifact_file_name(&artifact.file_name)?;
    validate_selector(&artifact)?;
    validate_sha256(&artifact.sha256)?;
    Ok(artifact)
}

/// 按固定字段构建元数据并校验唯一性、文件名与 URL。
pub fn build_metadata(
    release_base_url: &str,
    release_id: &str,
    version: &str,
    published_at: &str,
    mut artifacts: Vec<UpdateArtifact>,
) -> UpdateResult<UpdateMetadata> {
    validate_release_base_url(release_base_url)?;
    validate_release_id(release_id, version)?;
    validate_published_at(published_at)?;
    if artifacts.is_empty() {
        return Err("更新元数据至少需要一个制品".to_string());
    }
    let mut selectors = BTreeSet::new();
    let mut names = BTreeSet::new();
    for artifact in &artifacts {
        validate_selector(artifact)?;
        validate_artifact_file_name(&artifact.file_name)?;
        validate_sha256(&artifact.sha256)?;
        if artifact.size == 0 {
            return Err(format!("制品不能为空：{}", artifact.file_name));
        }
        let expected_url = release_artifact_url(release_base_url, release_id, &artifact.file_name);
        if artifact.url != expected_url {
            return Err(format!(
                "制品 URL 与 Release 地址不一致：{}",
                artifact.file_name
            ));
        }
        if !selectors.insert((
            artifact.platform.clone(),
            artifact.arch.clone(),
            artifact.format.clone(),
        )) {
            return Err("更新元数据存在重复的制品选择器".to_string());
        }
        if !names.insert(artifact.file_name.clone()) {
            return Err("更新元数据存在重复的制品文件名".to_string());
        }
    }
    artifacts.sort_by(|a, b| {
        (&a.platform, &a.arch, &a.format, &a.file_name).cmp(&(
            &b.platform,
            &b.arch,
            &b.format,
            &b.file_name,
        ))
    });
    Ok(UpdateMetadata {
        schema_version: METADATA_SCHEMA_VERSION,
        app: APP_NAME.to_string(),
        package_id: PACKAGE_ID.to_string(),
        version: version.to_string(),
        release_id: release_id.to_string(),
        published_at: published_at.to_string(),
        signature_key_id: SIGNATURE_KEY_ID.to_string(),
        artifacts,
    })
}

/// 验证签名与元数据，并返回完整文档与当前平台选中的制品。
pub fn verify_update_metadata_with_key(
    metadata_bytes: &[u8],
    signature_bytes: &[u8],
    requirements: &VerificationRequirements<'_>,
    trusted_public_key: &[u8; 32],
) -> UpdateResult<VerifiedUpdateDocument> {
    let signature: UpdateSignature =
        serde_json::from_slice(signature_bytes).map_err(|e| format!("更新签名格式无效：{e}"))?;
    if signature.schema_version != SIGNATURE_SCHEMA_VERSION {
        return Err("不支持的更新签名格式版本".to_string());
    }
    if signature.algorithm != SIGNATURE_ALGORITHM {
        return Err("不支持的更新签名算法".to_string());
    }
    if signature.key_id != SIGNATURE_KEY_ID {
        return Err(format!("不支持的更新签名密钥：{}", signature.key_id));
    }
    let signature_raw = decode_canonical_base64(&signature.signature, 64, "更新签名")?;
    let signature_value =
        Signature::from_slice(&signature_raw).map_err(|_| "更新签名字节无效".to_string())?;
    let verifying_key =
        VerifyingKey::from_bytes(trusted_public_key).map_err(|_| "更新验签公钥无效".to_string())?;
    let mut signed_bytes = Vec::with_capacity(SIGNATURE_CONTEXT.len() + metadata_bytes.len());
    signed_bytes.extend_from_slice(SIGNATURE_CONTEXT);
    signed_bytes.extend_from_slice(metadata_bytes);
    verifying_key
        .verify_strict(&signed_bytes, &signature_value)
        .map_err(|_| "更新元数据签名校验失败".to_string())?;

    let metadata: UpdateMetadata =
        serde_json::from_slice(metadata_bytes).map_err(|e| format!("更新元数据格式无效：{e}"))?;
    validate_metadata(&metadata, &signature, requirements)?;
    let artifact = select_artifact(&metadata, requirements.artifact)?;
    Ok(VerifiedUpdateDocument {
        artifact: VerifiedUpdateArtifact {
            version: metadata.version.clone(),
            url: artifact.url.clone(),
            file_name: artifact.file_name.clone(),
            size: artifact.size,
            sha256: artifact.sha256.clone(),
        },
        metadata,
    })
}

/// 使用内嵌受信任公钥验证元数据。
pub fn verify_update_metadata(
    metadata_bytes: &[u8],
    signature_bytes: &[u8],
    requirements: &VerificationRequirements<'_>,
) -> UpdateResult<VerifiedUpdateArtifact> {
    verify_update_metadata_with_key(
        metadata_bytes,
        signature_bytes,
        requirements,
        &TRUSTED_UPDATE_PUBLIC_KEY,
    )
    .map(|document| document.artifact)
}

fn validate_metadata(
    metadata: &UpdateMetadata,
    signature: &UpdateSignature,
    requirements: &VerificationRequirements<'_>,
) -> UpdateResult<()> {
    if metadata.schema_version != METADATA_SCHEMA_VERSION {
        return Err("不支持的更新元数据格式版本".to_string());
    }
    if metadata.signature_key_id != SIGNATURE_KEY_ID
        || metadata.signature_key_id != signature.key_id
    {
        return Err("更新元数据与签名的密钥标识不一致".to_string());
    }
    if metadata.app != APP_NAME {
        return Err("更新元数据应用标识不匹配".to_string());
    }
    if metadata.package_id != PACKAGE_ID {
        return Err("更新元数据包标识不匹配".to_string());
    }
    if metadata.version != requirements.expected_version {
        return Err(format!(
            "更新元数据版本不匹配（期望 {}，实际 {}）",
            requirements.expected_version, metadata.version
        ));
    }
    if metadata.release_id != requirements.expected_release_id {
        return Err(format!(
            "更新元数据 Release 标签不匹配（期望 {}，实际 {}）",
            requirements.expected_release_id, metadata.release_id
        ));
    }
    validate_release_id(&metadata.release_id, &metadata.version)?;
    validate_published_at(&metadata.published_at)?;
    let prefix = requirements.expected_artifact_url_prefix;
    if !prefix.starts_with("https://") || !prefix.ends_with('/') {
        return Err("更新制品地址前缀无效".to_string());
    }
    if metadata.artifacts.is_empty() {
        return Err("更新元数据没有制品".to_string());
    }
    let mut selectors = BTreeSet::new();
    let mut names = BTreeSet::new();
    for artifact in &metadata.artifacts {
        validate_selector(artifact)?;
        validate_artifact_file_name(&artifact.file_name)?;
        validate_sha256(&artifact.sha256)?;
        if artifact.size == 0 {
            return Err(format!("制品大小无效：{}", artifact.file_name));
        }
        let expected_url = format!("{prefix}{}", artifact.file_name);
        if artifact.url != expected_url {
            return Err(format!(
                "更新制品 URL 与 Release 地址不一致：{}",
                artifact.file_name
            ));
        }
        if !selectors.insert((
            artifact.platform.clone(),
            artifact.arch.clone(),
            artifact.format.clone(),
        )) {
            return Err("更新元数据存在重复的制品选择器".to_string());
        }
        if !names.insert(artifact.file_name.clone()) {
            return Err("更新元数据存在重复的制品文件名".to_string());
        }
    }
    Ok(())
}

fn select_artifact<'a>(
    metadata: &'a UpdateMetadata,
    query: ArtifactQuery<'_>,
) -> UpdateResult<&'a UpdateArtifact> {
    let mut matches = metadata.artifacts.iter().filter(|artifact| {
        artifact.platform == query.platform
            && artifact.arch == query.arch
            && artifact.format == query.format
    });
    let artifact = matches
        .next()
        .ok_or_else(|| "更新元数据中没有匹配当前平台的制品".to_string())?;
    if matches.next().is_some() {
        return Err("更新元数据中存在多个匹配当前平台的制品".to_string());
    }
    Ok(artifact)
}

/// 校验本地待发布制品集合与已验签元数据完全一致。
pub fn verify_local_artifacts(metadata: &UpdateMetadata, paths: &[PathBuf]) -> UpdateResult<()> {
    let mut local = BTreeMap::new();
    for path in paths {
        let file_name = path
            .file_name()
            .and_then(|name| name.to_str())
            .ok_or_else(|| format!("无法获取本地制品文件名：{}", path.display()))?
            .to_string();
        validate_artifact_file_name(&file_name)?;
        if local.insert(file_name.clone(), path).is_some() {
            return Err(format!("本地制品文件名重复：{file_name}"));
        }
    }
    if local.len() != metadata.artifacts.len() {
        return Err("本地制品集合与更新元数据不一致".to_string());
    }
    for artifact in &metadata.artifacts {
        let Some(path) = local.get(&artifact.file_name) else {
            return Err(format!("缺少元数据引用的本地制品：{}", artifact.file_name));
        };
        let file = std::fs::metadata(path)
            .map_err(|e| format!("读取本地制品失败 {}：{e}", path.display()))?;
        if !file.is_file() || file.len() != artifact.size {
            return Err(format!(
                "制品大小与元数据不一致：{}（期望 {}，实际 {}）",
                artifact.file_name,
                artifact.size,
                file.len()
            ));
        }
        let digest = sha256_file(path)?;
        if digest != artifact.sha256 {
            return Err(format!(
                "制品 SHA256 与元数据不一致：{}（期望 {}，实际 {}）",
                artifact.file_name, artifact.sha256, digest
            ));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    const TEST_SEED: [u8; 32] = [7u8; 32];

    fn test_signing_key() -> SigningKey {
        SigningKey::from_bytes(&TEST_SEED)
    }

    fn test_base_url() -> &'static str {
        "https://github.com/example/rustdesklocal/releases/download"
    }

    fn artifact(platform: &str, arch: &str, format: &str, file_name: &str) -> UpdateArtifact {
        UpdateArtifact {
            platform: platform.to_string(),
            arch: arch.to_string(),
            format: format.to_string(),
            url: release_artifact_url(test_base_url(), "v0.2.0", file_name),
            file_name: file_name.to_string(),
            size: 1234,
            sha256: sha256_bytes(file_name.as_bytes()),
        }
    }

    fn sample_metadata() -> UpdateMetadata {
        build_metadata(
            test_base_url(),
            "v0.2.0",
            "0.2.0",
            "2026-12-27T10:00:00Z",
            vec![
                artifact(
                    "windows",
                    "x86_64",
                    "zip",
                    "RustDeskLocal-v0.2.0-windows-x64.zip",
                ),
                artifact("windows", "x86_64", "exe", "RustDeskLocal.exe"),
            ],
        )
        .unwrap()
    }

    fn requirements() -> VerificationRequirements<'static> {
        VerificationRequirements {
            expected_version: "0.2.0",
            expected_release_id: "v0.2.0",
            expected_artifact_url_prefix: "https://github.com/example/rustdesklocal/releases/download/v0.2.0/",
            artifact: WINDOWS_X64_EXE,
        }
    }

    fn signed(metadata: &UpdateMetadata, key: &SigningKey) -> (Vec<u8>, Vec<u8>) {
        let metadata_bytes = stable_json(metadata).unwrap();
        let signature = sign_metadata_bytes(&metadata_bytes, key);
        (metadata_bytes, stable_json(&signature).unwrap())
    }

    #[test]
    fn 签名元数据往返并选出可执行文件() {
        let metadata = sample_metadata();
        let key = test_signing_key();
        let (metadata_bytes, signature_bytes) = signed(&metadata, &key);
        let document = verify_update_metadata_with_key(
            &metadata_bytes,
            &signature_bytes,
            &requirements(),
            &public_key_bytes(&key),
        )
        .unwrap();
        assert_eq!(document.artifact.version, "0.2.0");
        assert_eq!(document.artifact.file_name, "RustDeskLocal.exe");
        assert_eq!(document.artifact.url, metadata.artifacts[0].url);
        assert_eq!(document.metadata, metadata);
        // 元数据中的制品顺序稳定，便于签名输出可复现
        let reversed = build_metadata(
            test_base_url(),
            "v0.2.0",
            "0.2.0",
            "2026-12-27T10:00:00Z",
            vec![
                artifact("windows", "x86_64", "exe", "RustDeskLocal.exe"),
                artifact(
                    "windows",
                    "x86_64",
                    "zip",
                    "RustDeskLocal-v0.2.0-windows-x64.zip",
                ),
            ],
        )
        .unwrap();
        assert_eq!(metadata, reversed);
    }

    #[test]
    fn 元数据被篡改或公钥不匹配时拒绝() {
        let metadata = sample_metadata();
        let key = test_signing_key();
        let (metadata_bytes, signature_bytes) = signed(&metadata, &key);
        let mut tampered = metadata_bytes.clone();
        let position = tampered.iter().position(|b| *b == b'2').unwrap();
        tampered[position] = b'3';
        let err = verify_update_metadata_with_key(
            &tampered,
            &signature_bytes,
            &requirements(),
            &public_key_bytes(&key),
        )
        .unwrap_err();
        assert!(err.contains("签名"), "{err}");

        let other_key = SigningKey::from_bytes(&[9u8; 32]);
        let err = verify_update_metadata_with_key(
            &metadata_bytes,
            &signature_bytes,
            &requirements(),
            &public_key_bytes(&other_key),
        )
        .unwrap_err();
        assert!(err.contains("签名"), "{err}");
    }

    #[test]
    fn 签名文件格式与编码校验() {
        let metadata = sample_metadata();
        let key = test_signing_key();
        let (metadata_bytes, signature_bytes) = signed(&metadata, &key);
        let signature: UpdateSignature = serde_json::from_slice(&signature_bytes).unwrap();
        let verify = |sig: &UpdateSignature| {
            let bytes = stable_json(sig).unwrap();
            verify_update_metadata_with_key(
                &metadata_bytes,
                &bytes,
                &requirements(),
                &public_key_bytes(&key),
            )
        };
        let mut bad = signature.clone();
        bad.algorithm = "rsa".to_string();
        assert!(verify(&bad).is_err());
        let mut bad = signature.clone();
        bad.schema_version = 2;
        assert!(verify(&bad).is_err());
        let mut bad = signature.clone();
        bad.key_id = "other-key".to_string();
        assert!(verify(&bad).is_err());
        let mut bad = signature.clone();
        bad.signature = "not-base64".to_string();
        assert!(verify(&bad).is_err());
        let mut bad = signature.clone();
        let mut raw = STANDARD.decode(&bad.signature).unwrap();
        raw.pop();
        bad.signature = STANDARD.encode(raw);
        assert!(verify(&bad).is_err());
        // 非规范 Base64：去掉填充后无法按规范编码解码
        let mut non_canonical = signature.clone();
        let encoded = STANDARD.decode(&non_canonical.signature).unwrap();
        non_canonical.signature = STANDARD.encode(encoded).trim_end_matches('=').to_string();
        assert!(verify(&non_canonical).is_err());
        // 元数据内部密钥标识与签名不一致（重新签名后仍应被字段校验拒绝）
        let mut bad_metadata = metadata.clone();
        bad_metadata.signature_key_id = "other-key".to_string();
        let (bytes, sig_bytes) = signed(&bad_metadata, &key);
        let err = verify_update_metadata_with_key(
            &bytes,
            &sig_bytes,
            &requirements(),
            &public_key_bytes(&key),
        )
        .unwrap_err();
        assert!(err.contains("密钥标识"), "{err}");
    }

    #[test]
    fn 版本与_release_标签不匹配时拒绝() {
        let metadata = sample_metadata();
        let key = test_signing_key();
        let (metadata_bytes, signature_bytes) = signed(&metadata, &key);
        let mut req = requirements();
        req.expected_version = "0.3.0";
        let err = verify_update_metadata_with_key(
            &metadata_bytes,
            &signature_bytes,
            &req,
            &public_key_bytes(&key),
        )
        .unwrap_err();
        assert!(err.contains("版本不匹配"), "{err}");

        let mut req = requirements();
        req.expected_release_id = "v0.3.0";
        let err = verify_update_metadata_with_key(
            &metadata_bytes,
            &signature_bytes,
            &req,
            &public_key_bytes(&key),
        )
        .unwrap_err();
        assert!(err.contains("Release 标签不匹配"), "{err}");
    }

    #[test]
    fn 摘要错误时拒绝且签名不覆盖错误元数据() {
        let mut metadata = sample_metadata();
        metadata.app = "other".to_string();
        let key = test_signing_key();
        let (bytes, sig_bytes) = signed(&metadata, &key);
        let err = verify_update_metadata_with_key(
            &bytes,
            &sig_bytes,
            &requirements(),
            &public_key_bytes(&key),
        )
        .unwrap_err();
        assert!(err.contains("应用标识"), "{err}");

        let mut metadata = sample_metadata();
        metadata.artifacts[0].sha256 = "abc".to_string();
        let (bytes, sig_bytes) = signed(&metadata, &key);
        let err = verify_update_metadata_with_key(
            &bytes,
            &sig_bytes,
            &requirements(),
            &public_key_bytes(&key),
        )
        .unwrap_err();
        assert!(err.contains("SHA256"), "{err}");

        let mut metadata = sample_metadata();
        metadata.artifacts[0].size = 0;
        let (bytes, sig_bytes) = signed(&metadata, &key);
        let err = verify_update_metadata_with_key(
            &bytes,
            &sig_bytes,
            &requirements(),
            &public_key_bytes(&key),
        )
        .unwrap_err();
        assert!(err.contains("大小"), "{err}");
    }

    #[test]
    fn 制品地址文件名与选择器必须合法且唯一() {
        let key = test_signing_key();
        let verify_metadata = |metadata: &UpdateMetadata| {
            let (bytes, sig_bytes) = signed(metadata, &key);
            verify_update_metadata_with_key(
                &bytes,
                &sig_bytes,
                &requirements(),
                &public_key_bytes(&key),
            )
        };
        let mut metadata = sample_metadata();
        metadata.artifacts[0].url = "https://example.com/evil.exe".to_string();
        let err = verify_metadata(&metadata).unwrap_err();
        assert!(err.contains("URL"), "{err}");

        let mut metadata = sample_metadata();
        metadata.artifacts[0].file_name = "../evil.exe".to_string();
        let err = verify_metadata(&metadata).unwrap_err();
        assert!(err.contains("文件名"), "{err}");

        let mut metadata = sample_metadata();
        let mut duplicate = metadata.artifacts[0].clone();
        duplicate.file_name = "another.zip".to_string();
        duplicate.url = format!(
            "{}{}",
            requirements().expected_artifact_url_prefix,
            duplicate.file_name
        );
        metadata.artifacts.push(duplicate);
        let err = verify_metadata(&metadata).unwrap_err();
        assert!(err.contains("重复"), "{err}");

        let mut metadata = sample_metadata();
        metadata.artifacts.retain(|a| a.format == "zip");
        let err = verify_metadata(&metadata).unwrap_err();
        assert!(err.contains("没有匹配"), "{err}");

        let mut metadata = sample_metadata();
        metadata.artifacts.clear();
        let err = verify_metadata(&metadata).unwrap_err();
        assert!(err.contains("没有制品"), "{err}");
    }

    #[test]
    fn release_标签版本与公钥校验() {
        assert!(validate_release_id("v0.2.0", "0.2.0").is_ok());
        assert!(validate_release_id("0.2.0", "0.2.0").is_ok());
        assert!(validate_release_id("v0.2.0", "0.3.0").is_err());
        assert!(validate_release_id("v0.0.0", "0.0.0").is_err());
        assert!(validate_release_id("../v0.2.0", "0.2.0").is_err());
        assert!(validate_release_id("v0.2.0?x=1", "0.2.0").is_err());
        assert!(validate_version("0.2.0-beta.1").is_ok());
        assert!(validate_version("../0.2.0").is_err());
        assert!(validate_release_base_url("https://github.com/a/b/releases/download").is_ok());
        assert!(validate_release_base_url("http://github.com/a/b").is_err());
        assert!(validate_release_base_url("https://github.com/a/b/").is_err());
        assert!(validate_release_base_url("https://user@github.com/a/b").is_err());
        assert!(VerifyingKey::from_bytes(&TRUSTED_UPDATE_PUBLIC_KEY).is_ok());
        assert_ne!(TRUSTED_UPDATE_PUBLIC_KEY, [0u8; 32]);
    }

    #[test]
    fn 发布时间格式校验() {
        for valid in [
            "2026-12-27T10:00:00Z",
            "2026-12-27t10:00:00z",
            "2026-12-27T10:00:00.123+08:00",
            "2024-02-29T23:59:59-05:30",
        ] {
            assert!(validate_published_at(valid).is_ok(), "{valid}");
        }
        for invalid in [
            "2026-12-27 10:00:00Z",
            "2026-13-01T00:00:00Z",
            "2025-02-29T00:00:00Z",
            "2026-12-27T24:00:00Z",
            "2026-12-27T10:00:00",
            "2026-12-27T10:00:00+99:00",
            "2026-12-27T10:00:00.abcZ",
        ] {
            assert!(validate_published_at(invalid).is_err(), "{invalid}");
        }
    }

    #[test]
    fn 签名种子与基线编码工具() {
        let seed = STANDARD.encode([7u8; 32]);
        let key = signing_key_from_seed_base64(&seed).unwrap();
        assert_eq!(key.to_bytes(), TEST_SEED);
        assert_eq!(
            encode_base64(&public_key_bytes(&key)),
            STANDARD.encode(public_key_bytes(&key))
        );
        assert!(signing_key_from_seed_base64("").is_err());
        assert!(signing_key_from_seed_base64(&seed.trim_end_matches('=')).is_err());
        let too_short = STANDARD.encode([7u8; 31]);
        assert!(signing_key_from_seed_base64(&too_short).is_err());
    }

    #[test]
    fn 本地制品集合校验() {
        let key = test_signing_key();
        let dir = std::env::temp_dir().join(format!(
            "restdesk-update-test-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let exe = dir.join("RustDeskLocal.exe");
        let zip = dir.join("RustDeskLocal-v0.2.0-windows-x64.zip");
        std::fs::write(&exe, b"exe-data").unwrap();
        std::fs::write(&zip, b"zip-data").unwrap();
        let artifacts = vec![
            artifact_from_path("windows", "x86_64", "exe", &exe, test_base_url(), "v0.2.0")
                .unwrap(),
            artifact_from_path("windows", "x86_64", "zip", &zip, test_base_url(), "v0.2.0")
                .unwrap(),
        ];
        let metadata = build_metadata(
            test_base_url(),
            "v0.2.0",
            "0.2.0",
            "2026-12-27T10:00:00Z",
            artifacts,
        )
        .unwrap();
        let (bytes, sig_bytes) = signed(&metadata, &key);
        let document = verify_update_metadata_with_key(
            &bytes,
            &sig_bytes,
            &requirements(),
            &public_key_bytes(&key),
        )
        .unwrap();
        verify_local_artifacts(&document.metadata, &[exe.clone(), zip.clone()]).unwrap();

        // 多传一个制品、缺少一个制品或修改内容都应拒绝
        let extra = dir.join("extra.bin");
        std::fs::write(&extra, b"extra").unwrap();
        assert!(
            verify_local_artifacts(&document.metadata, &[exe.clone(), zip.clone(), extra]).is_err()
        );
        assert!(verify_local_artifacts(&document.metadata, &[exe.clone()]).is_err());
        std::fs::write(&exe, b"modified").unwrap();
        assert!(verify_local_artifacts(&document.metadata, &[exe.clone(), zip.clone()]).is_err());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
