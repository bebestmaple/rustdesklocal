//! 传输加密协商、临时密钥交换（前向保密）与主机签名身份。
//!
//! 握手流程（参照 RustDesk 的临时密钥 + 签名身份机制）：
//! 1. 被控端在 `Challenge` 中下发本次连接临时生成的 X25519 公钥与长期 Ed25519 签名公钥；
//! 2. 主控端生成自己的临时 X25519 密钥对，把公钥放进 `AuthRequest`；
//! 3. 被控端用长期 Ed25519 私钥签名完整握手 transcript，随 `AuthResult` 返回；
//! 4. 双方用 X25519 共享密钥 + transcript 摘要经 HKDF-SHA256 派生两条方向会话密钥；
//! 5. 主控端校验签名，并按设备码固定（TOFU）被控端身份公钥，后续不匹配直接拒绝。
//!
//! 即使访问密码日后泄露，或攻击者录下历史流量，也无法解密过去的会话（前向保密）。

use std::fmt;

use curve25519_dalek::montgomery::MontgomeryPoint;
use ed25519_dalek::{Signature, Signer, SigningKey, VerifyingKey};
use hkdf::Hkdf;
use rand::RngCore;
use rand::rngs::OsRng;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::auth::{from_hex, to_hex};

/// 单条会话密钥长度（32 字节，ChaCha20-Poly1305）。
pub const SESSION_KEY_LEN: usize = 32;
/// 一次派生产出的密钥总长度：两条方向密钥。
pub const SESSION_KEYS_LEN: usize = SESSION_KEY_LEN * 2;
/// X25519 公钥/私钥字节长度。
pub const X25519_KEY_LEN: usize = 32;
/// Ed25519 公钥/私钥种子字节长度。
pub const ED25519_KEY_LEN: usize = 32;
/// Ed25519 签名字节长度。
pub const ED25519_SIGNATURE_LEN: usize = 64;
/// 密钥派生用途标识（前向保密会话密钥）。
const HKDF_INFO_PFS: &[u8] = b"restdesk-e2e-pfs-v1";
/// 握手 transcript 域分离前缀。
const TRANSCRIPT_CONTEXT: &[u8] = b"restdesk-local-handshake-v2";

/// 传输加密设置（主控端与被控端各自配置，握手时协商）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EncryptionMode {
    /// 关闭传输加密（明文传输，仅建议在完全可信的隔离网络使用）
    Off,
    /// 优先加密：对端支持则加密，对端关闭则退回明文
    #[default]
    Preferred,
    /// 强制加密：对端关闭时直接拒绝连接
    Required,
}

impl EncryptionMode {
    /// 握手 transcript 中使用的稳定编号。
    pub fn code(self) -> u8 {
        match self {
            Self::Off => 0,
            Self::Preferred => 1,
            Self::Required => 2,
        }
    }

    /// 是否要求必须加密。
    pub fn is_required(self) -> bool {
        matches!(self, Self::Required)
    }

    /// 是否允许明文（关闭或优先）。
    pub fn allows_plaintext(self) -> bool {
        !self.is_required()
    }

    /// 面向用户的中文名称。
    pub fn zh_name(self) -> &'static str {
        match self {
            Self::Off => "关闭（明文）",
            Self::Preferred => "优先加密",
            Self::Required => "强制加密",
        }
    }
}

/// 协商错误：双方的加密要求冲突。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct EncryptionMismatch;

/// 协商最终是否启用加密。
///
/// 规则：
/// - 任意一方为 `Required`，另一方为 `Off` → 冲突；
/// - 双方都不为 `Off`（均为 `Preferred`/`Required`）→ 启用；
/// - 其余情况（任一方为 `Off` 且没人强制）→ 退回明文。
pub fn negotiate_encryption(
    host: EncryptionMode,
    client: EncryptionMode,
) -> Result<bool, EncryptionMismatch> {
    if (host.is_required() && client == EncryptionMode::Off)
        || (client.is_required() && host == EncryptionMode::Off)
    {
        return Err(EncryptionMismatch);
    }
    Ok(host != EncryptionMode::Off && client != EncryptionMode::Off)
}

/// 密钥交换 / 签名身份错误。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CryptoError {
    /// 十六进制密钥参数长度或格式非法
    InvalidKey,
    /// X25519 协商结果全零（无效或低阶公钥），必须拒绝
    WeakKey,
    /// Ed25519 签名校验失败
    InvalidSignature,
}

impl fmt::Display for CryptoError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidKey => write!(f, "密钥参数格式非法"),
            Self::WeakKey => write!(f, "X25519 密钥交换得到全零共享密钥"),
            Self::InvalidSignature => write!(f, "Ed25519 握手签名校验失败"),
        }
    }
}

impl std::error::Error for CryptoError {}

/// 把 32 字节十六进制字符串解析为定长数组。
pub fn decode_hex32(hex: &str) -> Result<[u8; 32], CryptoError> {
    let bytes = from_hex(hex.trim()).ok_or(CryptoError::InvalidKey)?;
    bytes.try_into().map_err(|_| CryptoError::InvalidKey)
}

/// 本次连接临时生成的 X25519 密钥对（前向保密）。
pub struct EphemeralKeypair {
    secret: [u8; X25519_KEY_LEN],
    public: [u8; X25519_KEY_LEN],
}

impl EphemeralKeypair {
    /// 用系统安全随机数生成临时密钥对。
    pub fn generate() -> Self {
        let mut secret = [0u8; X25519_KEY_LEN];
        OsRng.fill_bytes(&mut secret);
        Self::from_secret(secret)
    }

    /// 从给定私钥字节构造（主要供测试使用）。
    pub fn from_secret(secret: [u8; X25519_KEY_LEN]) -> Self {
        let public = MontgomeryPoint::mul_base_clamped(secret).to_bytes();
        Self { secret, public }
    }

    /// 本端临时公钥字节。
    pub fn public_bytes(&self) -> [u8; X25519_KEY_LEN] {
        self.public
    }

    /// 本端临时公钥十六进制（放入握手消息）。
    pub fn public_hex(&self) -> String {
        to_hex(&self.public)
    }

    /// 计算与对端临时公钥的 X25519 共享密钥；全零结果会被拒绝。
    pub fn shared_secret(
        &self,
        peer_public: &[u8; X25519_KEY_LEN],
    ) -> Result<[u8; SESSION_KEY_LEN], CryptoError> {
        let shared = MontgomeryPoint(*peer_public)
            .mul_clamped(self.secret)
            .to_bytes();
        if shared.iter().all(|&b| b == 0) {
            return Err(CryptoError::WeakKey);
        }
        Ok(shared)
    }
}

/// 被控端长期 Ed25519 签名身份：用于签名握手 transcript，主控端据此固定（TOFU）设备身份。
#[derive(Clone)]
pub struct HostIdentity {
    signing: SigningKey,
    public: [u8; ED25519_KEY_LEN],
}

impl HostIdentity {
    /// 生成新的随机长期身份。
    pub fn generate() -> Self {
        let mut secret = [0u8; ED25519_KEY_LEN];
        OsRng.fill_bytes(&mut secret);
        Self::from_secret_bytes(&secret)
    }

    /// 从 32 字节私钥种子构造。
    pub fn from_secret_bytes(secret: &[u8; ED25519_KEY_LEN]) -> Self {
        let signing = SigningKey::from_bytes(secret);
        let public = signing.verifying_key().to_bytes();
        Self { signing, public }
    }

    /// 从十六进制私钥种子构造；格式非法返回 `None`。
    pub fn from_secret_hex(hex: &str) -> Option<Self> {
        let secret = decode_hex32(hex).ok()?;
        Some(Self::from_secret_bytes(&secret))
    }

    /// 私钥种子十六进制（仅用于本机持久化保存）。
    pub fn secret_hex(&self) -> String {
        to_hex(&self.signing.to_bytes())
    }

    /// 公钥字节。
    pub fn public_bytes(&self) -> [u8; ED25519_KEY_LEN] {
        self.public
    }

    /// 公钥十六进制（展示给主控端并用于身份固定）。
    pub fn public_hex(&self) -> String {
        to_hex(&self.public)
    }

    /// 对消息签名，返回 64 字节签名。
    pub fn sign(&self, message: &[u8]) -> [u8; ED25519_SIGNATURE_LEN] {
        self.signing.sign(message).to_bytes()
    }

    /// 校验对端公钥（十六进制）对消息的签名（十六进制）。
    pub fn verify(
        public_hex: &str,
        message: &[u8],
        signature_hex: &str,
    ) -> Result<(), CryptoError> {
        let public = decode_hex32(public_hex)?;
        let verifying = VerifyingKey::from_bytes(&public).map_err(|_| CryptoError::InvalidKey)?;
        let sig_bytes = from_hex(signature_hex.trim()).ok_or(CryptoError::InvalidSignature)?;
        let sig_array: [u8; ED25519_SIGNATURE_LEN] = sig_bytes
            .try_into()
            .map_err(|_| CryptoError::InvalidSignature)?;
        let signature = Signature::from_bytes(&sig_array);
        verifying
            .verify_strict(message, &signature)
            .map_err(|_| CryptoError::InvalidSignature)
    }

    /// 面向用户的短指纹（公钥 SHA-256 前 8 字节按组展示），用于人工核对固定身份。
    pub fn fingerprint(public_hex: &str) -> Option<String> {
        let public = decode_hex32(public_hex).ok()?;
        let digest = Sha256::digest(public);
        let hex = to_hex(&digest[..8]);
        Some(
            hex.as_bytes()
                .chunks(4)
                .map(|c| String::from_utf8_lossy(c).to_uppercase())
                .collect::<Vec<_>>()
                .join("-"),
        )
    }
}

/// 握手 transcript 的全部绑定字段（由被控端签名、主控端校验）。
///
/// 除基础会话参数外，还绑定登录范围（连接类型、终端服务编号与持久化标志、
/// 端口转发登录目标），对应 RustDesk `login_scope_digest` 将审批/白名单决策
/// 与同一主控端身份和会话范围绑定的意图，防止审批后篡改登录范围。
pub struct HandshakeTranscript<'a> {
    pub protocol: u32,
    pub device_id: &'a str,
    pub hostname: &'a str,
    pub host_nonce: &'a str,
    pub client_nonce: &'a str,
    pub hmac: &'a str,
    pub client_name: &'a str,
    pub client_device_id: &'a str,
    pub switch_uuid: &'a str,
    pub conn_type: u8,
    pub terminal_service_id: &'a str,
    pub terminal_persistent: bool,
    pub port_forward_host: &'a str,
    pub port_forward_port: u32,
    pub challenge_encryption: u8,
    pub client_encryption: u8,
    pub approval_mode: u8,
    pub host_ephemeral_pub: [u8; X25519_KEY_LEN],
    pub client_ephemeral_pub: [u8; X25519_KEY_LEN],
    pub encryption: bool,
}

/// 计算握手 transcript 的 SHA-256 摘要；字段全部按长度前缀/定长编码，避免拼接歧义。
pub fn handshake_transcript(t: &HandshakeTranscript<'_>) -> [u8; 32] {
    let mut hasher = Sha256::new();
    hasher.update((TRANSCRIPT_CONTEXT.len() as u32).to_be_bytes());
    hasher.update(TRANSCRIPT_CONTEXT);
    for field in [
        t.device_id,
        t.hostname,
        t.host_nonce,
        t.client_nonce,
        t.hmac,
        t.client_name,
        t.client_device_id,
        t.switch_uuid,
        t.terminal_service_id,
        t.port_forward_host,
    ] {
        hasher.update((field.len() as u32).to_be_bytes());
        hasher.update(field.as_bytes());
    }
    hasher.update(t.protocol.to_be_bytes());
    hasher.update(t.port_forward_port.to_be_bytes());
    hasher.update([
        t.conn_type,
        u8::from(t.terminal_persistent),
        t.challenge_encryption,
        t.client_encryption,
        t.approval_mode,
    ]);
    hasher.update(t.host_ephemeral_pub);
    hasher.update(t.client_ephemeral_pub);
    hasher.update([u8::from(t.encryption)]);
    hasher.finalize().into()
}

/// 由 X25519 共享密钥与握手 transcript 摘要派生两条方向密钥。
///
/// 返回 `(主控端→被控端密钥, 被控端→主控端密钥)`；每次连接临时密钥不同，
/// 派生结果随之不同，从而具备前向保密；同时把完整握手参数绑定进会话密钥。
pub fn derive_session_keys(
    shared_secret: &[u8; SESSION_KEY_LEN],
    transcript: &[u8; 32],
) -> ([u8; SESSION_KEY_LEN], [u8; SESSION_KEY_LEN]) {
    let hk = Hkdf::<Sha256>::new(Some(transcript), shared_secret);
    let mut okm = [0u8; SESSION_KEYS_LEN];
    hk.expand(HKDF_INFO_PFS, &mut okm)
        .expect("32/64 字节在 HKDF-SHA256 输出上限内");
    let mut c2h = [0u8; SESSION_KEY_LEN];
    let mut h2c = [0u8; SESSION_KEY_LEN];
    c2h.copy_from_slice(&okm[..SESSION_KEY_LEN]);
    h2c.copy_from_slice(&okm[SESSION_KEY_LEN..]);
    (c2h, h2c)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn 加密模式中文名与属性() {
        assert_eq!(EncryptionMode::default(), EncryptionMode::Preferred);
        assert!(EncryptionMode::Required.is_required());
        assert!(!EncryptionMode::Required.allows_plaintext());
        assert!(EncryptionMode::Off.allows_plaintext());
        assert!(EncryptionMode::Preferred.allows_plaintext());
        for m in [
            EncryptionMode::Off,
            EncryptionMode::Preferred,
            EncryptionMode::Required,
        ] {
            assert!(!m.zh_name().is_empty());
        }
    }

    #[test]
    fn 加密协商矩阵() {
        use EncryptionMode::*;
        // 双方都不为 Off：启用加密
        assert_eq!(negotiate_encryption(Preferred, Preferred), Ok(true));
        assert_eq!(negotiate_encryption(Preferred, Required), Ok(true));
        assert_eq!(negotiate_encryption(Required, Preferred), Ok(true));
        assert_eq!(negotiate_encryption(Required, Required), Ok(true));
        // 一方 Off、没有强制要求：明文
        assert_eq!(negotiate_encryption(Off, Off), Ok(false));
        assert_eq!(negotiate_encryption(Off, Preferred), Ok(false));
        assert_eq!(negotiate_encryption(Preferred, Off), Ok(false));
        // 强制要求 vs 关闭：冲突
        assert_eq!(negotiate_encryption(Required, Off), Err(EncryptionMismatch));
        assert_eq!(negotiate_encryption(Off, Required), Err(EncryptionMismatch));
    }

    #[test]
    fn 临时密钥交换双方共享密钥一致且拒绝弱公钥() {
        let host = EphemeralKeypair::generate();
        let client = EphemeralKeypair::generate();
        let host_shared = host.shared_secret(&client.public_bytes()).unwrap();
        let client_shared = client.shared_secret(&host.public_bytes()).unwrap();
        assert_eq!(host_shared, client_shared);
        assert_ne!(host_shared, [0u8; 32]);

        // 每次生成的临时密钥不同（前向保密前提）
        let host2 = EphemeralKeypair::generate();
        assert_ne!(host.public_bytes(), host2.public_bytes());
        let shared2 = host2.shared_secret(&client.public_bytes()).unwrap();
        assert_ne!(host_shared, shared2);

        // 全零公钥产生全零共享密钥，必须拒绝
        let weak = [0u8; 32];
        assert_eq!(host.shared_secret(&weak), Err(CryptoError::WeakKey));
    }

    #[test]
    fn 主机签名身份可持久化并校验握手摘要() {
        let identity = HostIdentity::generate();
        let restored = HostIdentity::from_secret_hex(&identity.secret_hex()).unwrap();
        assert_eq!(identity.public_hex(), restored.public_hex());

        let mut transcript = [7u8; 32];
        let sig = identity.sign(&transcript);
        assert_eq!(
            HostIdentity::verify(&identity.public_hex(), &transcript, &to_hex(&sig)),
            Ok(())
        );
        transcript[0] ^= 1;
        assert_eq!(
            HostIdentity::verify(&identity.public_hex(), &transcript, &to_hex(&sig)),
            Err(CryptoError::InvalidSignature)
        );
        // 其他身份公钥不能通过校验
        let other = HostIdentity::generate();
        assert_eq!(
            HostIdentity::verify(&other.public_hex(), &[7u8; 32], &to_hex(&sig)),
            Err(CryptoError::InvalidSignature)
        );
        // 指纹稳定且格式为 4 组十六进制
        let fp = HostIdentity::fingerprint(&identity.public_hex()).unwrap();
        assert_eq!(fp.len(), 19);
        assert_eq!(fp.matches('-').count(), 3);
    }

    fn base_transcript() -> HandshakeTranscript<'static> {
        HandshakeTranscript {
            protocol: 1,
            device_id: "123456789",
            hostname: "host",
            host_nonce: "h1",
            client_nonce: "c1",
            hmac: "abc",
            client_name: "client",
            client_device_id: "987654321",
            switch_uuid: "",
            conn_type: 0,
            terminal_service_id: "",
            terminal_persistent: false,
            port_forward_host: "",
            port_forward_port: 0,
            challenge_encryption: 1,
            client_encryption: 1,
            approval_mode: 0,
            host_ephemeral_pub: [1u8; 32],
            client_ephemeral_pub: [2u8; 32],
            encryption: true,
        }
    }

    #[test]
    fn 会话密钥由共享密钥与握手摘要派生且方向隔离() {
        let shared = [9u8; 32];
        let t1 = handshake_transcript(&base_transcript());
        let (a1, b1) = derive_session_keys(&shared, &t1);
        let (a2, b2) = derive_session_keys(&shared, &t1);
        assert_eq!(a1, a2);
        assert_eq!(b1, b2);
        assert_ne!(a1, b1, "两条方向密钥必须不同");

        // 共享密钥、transcript 或任一握手参数变化都会改变派生密钥
        let (a3, _) = derive_session_keys(&[10u8; 32], &t1);
        assert_ne!(a3, a1);
        let mut t2 = t1;
        t2[0] ^= 1;
        let (a4, _) = derive_session_keys(&shared, &t2);
        assert_ne!(a4, a1);
        let mut other = base_transcript();
        other.client_ephemeral_pub = [3u8; 32];
        let t3 = handshake_transcript(&other);
        assert_ne!(t3, t1);
    }

    #[test]
    fn 握手摘要绑定端口转发与终端登录范围字段() {
        let base = handshake_transcript(&base_transcript());

        // 端口转发登录目标的主机或端口任一变化都必须改变摘要
        let mut host = base_transcript();
        host.port_forward_host = "localhost";
        host.port_forward_port = 3389;
        let pf = handshake_transcript(&host);
        assert_ne!(pf, base);
        let mut other_port = base_transcript();
        other_port.port_forward_host = "localhost";
        other_port.port_forward_port = 3390;
        assert_ne!(handshake_transcript(&other_port), pf);
        let mut other_host = base_transcript();
        other_host.port_forward_host = "192.168.1.5";
        other_host.port_forward_port = 3389;
        assert_ne!(handshake_transcript(&other_host), pf);

        // 终端服务编号与断线保留标志必须纳入摘要，防止审批后切换复用目标
        let mut terminal = base_transcript();
        terminal.conn_type = 3;
        terminal.terminal_service_id = "svc-a";
        let term_a = handshake_transcript(&terminal);
        terminal.terminal_persistent = true;
        let term_a_persistent = handshake_transcript(&terminal);
        assert_ne!(term_a_persistent, term_a);
        terminal.terminal_service_id = "svc-b";
        assert_ne!(handshake_transcript(&terminal), term_a_persistent);
        assert_ne!(term_a, base);

        // 被控端对原始登录范围签名后，主控端若把目标替换为其他主机/端口必须验签失败
        let identity = HostIdentity::generate();
        let sig = identity.sign(&base);
        let sig_hex = crate::auth::to_hex(&sig);
        assert_eq!(
            HostIdentity::verify(&identity.public_hex(), &base, &sig_hex),
            Ok(())
        );
        let mut tampered = base_transcript();
        tampered.port_forward_host = "127.0.0.1";
        tampered.port_forward_port = 3389;
        let tampered_digest = handshake_transcript(&tampered);
        assert_eq!(
            HostIdentity::verify(&identity.public_hex(), &tampered_digest, &sig_hex),
            Err(CryptoError::InvalidSignature)
        );
    }
}
