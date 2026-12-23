//! 帧级 AEAD 加密：对握手完成后的每一帧负载做 ChaCha20-Poly1305 加密，
//! 并将帧类型作为附加认证数据（AAD），防止窃听、篡改与帧类型替换。

use std::io;

use chacha20poly1305::aead::{Aead, KeyInit, Payload};
use chacha20poly1305::{ChaCha20Poly1305, Key, Nonce};
use restdesk_protocol::frame::FrameKind;

/// 单个方向的分帧加解密器（内部维护递增计数器，保证 nonce 不重复）。
pub struct FrameCipher {
    cipher: ChaCha20Poly1305,
    counter: u64,
}

impl FrameCipher {
    /// 用 32 字节会话密钥创建加密器，计数器从 0 开始。
    pub fn new(key: &[u8; 32]) -> Self {
        let cipher = ChaCha20Poly1305::new(Key::from_slice(key));
        Self { cipher, counter: 0 }
    }

    /// 当前计数器值（便于测试）。
    pub fn counter(&self) -> u64 {
        self.counter
    }

    /// 生成下一个 nonce：4 字节 0 前缀 + 8 字节大端计数器。
    fn next_nonce(counter: u64) -> Nonce {
        let mut nonce = [0u8; 12];
        nonce[4..].copy_from_slice(&counter.to_be_bytes());
        *Nonce::from_slice(&nonce)
    }

    /// 加密一帧负载并推进计数器。
    pub fn seal(&mut self, kind: FrameKind, payload: &[u8]) -> io::Result<Vec<u8>> {
        let nonce = Self::next_nonce(self.counter);
        let aad = [kind.as_u8()];
        let out = self
            .cipher
            .encrypt(
                &nonce,
                Payload {
                    msg: payload,
                    aad: &aad,
                },
            )
            .map_err(|_| io::Error::new(io::ErrorKind::Other, "帧加密失败"))?;
        self.counter = self
            .counter
            .checked_add(1)
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "加密计数器溢出"))?;
        Ok(out)
    }

    /// 解密一帧负载并推进计数器；认证失败（密钥不符/被篡改/帧类型被替换）时报错。
    pub fn open(&mut self, kind: FrameKind, payload: &[u8]) -> io::Result<Vec<u8>> {
        let nonce = Self::next_nonce(self.counter);
        let aad = [kind.as_u8()];
        let out = self
            .cipher
            .decrypt(
                &nonce,
                Payload {
                    msg: payload,
                    aad: &aad,
                },
            )
            .map_err(|_| {
                io::Error::new(
                    io::ErrorKind::InvalidData,
                    "帧解密失败（密钥不匹配或数据被篡改）",
                )
            })?;
        self.counter = self
            .counter
            .checked_add(1)
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "加密计数器溢出"))?;
        Ok(out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn 加解密往返且密文不含明文() {
        let key = [7u8; 32];
        let mut tx = FrameCipher::new(&key);
        let mut rx = FrameCipher::new(&key);
        let plain = b"{\"secret\":\"hello\"}";
        let cipher = tx.seal(FrameKind::Input, plain).unwrap();
        assert_ne!(cipher, plain);
        assert_eq!(
            cipher.len(),
            plain.len() + 16,
            "应附加 16 字节 Poly1305 标签"
        );
        assert_eq!(tx.counter(), 1);
        let back = rx.open(FrameKind::Input, &cipher).unwrap();
        assert_eq!(back, plain);
        assert_eq!(rx.counter(), 1);
        // 第二帧使用不同 nonce，相同明文密文不同
        let c1 = tx.seal(FrameKind::Input, b"same").unwrap();
        let c2 = tx.seal(FrameKind::Input, b"same").unwrap();
        assert_ne!(c1, c2);
        assert_eq!(rx.open(FrameKind::Input, &c1).unwrap(), b"same");
        assert_eq!(rx.open(FrameKind::Input, &c2).unwrap(), b"same");
    }

    #[test]
    fn 篡改密文或帧类型会失败() {
        let key = [9u8; 32];
        let mut tx = FrameCipher::new(&key);
        let mut rx = FrameCipher::new(&key);
        let mut cipher = tx.seal(FrameKind::Auth, b"data").unwrap();
        cipher[0] ^= 0xFF;
        let err = rx.open(FrameKind::Auth, &cipher).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);

        let mut tx2 = FrameCipher::new(&key);
        let mut rx2 = FrameCipher::new(&key);
        let cipher = tx2.seal(FrameKind::Input, b"data").unwrap();
        // 换成其他帧类型作为 AAD 应认证失败
        assert!(rx2.open(FrameKind::Quality, &cipher).is_err());
    }

    #[test]
    fn 密钥不同无法解密且计数器不同步() {
        let mut tx = FrameCipher::new(&[1u8; 32]);
        let mut rx = FrameCipher::new(&[2u8; 32]);
        let cipher = tx.seal(FrameKind::Ping, b"x").unwrap();
        assert!(rx.open(FrameKind::Ping, &cipher).is_err());

        // 同一密钥但接收端计数器错位会解密失败
        let mut tx = FrameCipher::new(&[3u8; 32]);
        let mut rx = FrameCipher::new(&[3u8; 32]);
        let c1 = tx.seal(FrameKind::Ping, b"1").unwrap();
        let c2 = tx.seal(FrameKind::Ping, b"2").unwrap();
        // 先喂第 2 帧，接收端计数器仍为 0 → 解密失败且计数器不前进
        assert!(rx.open(FrameKind::Ping, &c2).is_err());
        assert_eq!(rx.counter(), 0);
        // 按顺序喂第 1 帧可正常解密
        assert_eq!(rx.open(FrameKind::Ping, &c1).unwrap(), b"1");
        assert_eq!(rx.open(FrameKind::Ping, &c2).unwrap(), b"2");
    }
}
