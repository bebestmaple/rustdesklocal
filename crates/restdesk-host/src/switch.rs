//! 切换控制端（Switch Sides）的一次性授权与待回连请求登记。
//!
//! 流程与 RustDesk 的 `SWITCH_SIDES_UUID` / `PENDING_SWITCH_SIDES_UUID` 对应：
//! - 发起切换的一端先登记“期望对端设备码 + 一次性 UUID + 10 秒有效期”；
//! - 对端携带该 UUID 回连时一次性消费，成功后该 UUID 立即失效并拒绝重放；
//! - 收到切换请求的被控端登记一条待回连请求，由桌面端取出后发起反向连接。

use std::net::SocketAddr;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use restdesk_protocol::is_valid_switch_uuid;

/// 切换 UUID 有效期（与 RustDesk 的 `SWITCH_SIDES_UUID_TTL` 保持 10 秒）。
pub const SWITCH_UUID_TTL: Duration = Duration::from_secs(10);

/// 被控端收到 `SwitchSides` 请求后登记、供桌面端取出并发起反向连接的任务。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SwitchOutboundRequest {
    /// 一次性切换 UUID
    pub uuid: String,
    /// 回连目标地址（发起方来源 IP + 其监听的控制端口）
    pub target_addr: SocketAddr,
    /// 发起方设备码（用于校验回连身份与界面展示）
    pub peer_device_id: String,
    /// 发起方名称（用于界面提示）
    pub peer_name: String,
}

#[derive(Debug, Clone)]
struct SwitchExpectation {
    peer_device_id: String,
    uuid: String,
    expires_at: Instant,
}

/// 切换控制端状态（挂在 `HostState` 内，随被控端进程共享）。
#[derive(Default)]
pub struct SwitchRegistry {
    /// 本机发出切换请求后，等待对端携带 UUID 回连的一次性期望
    expect: Mutex<Option<SwitchExpectation>>,
    /// 收到对端切换请求后，待桌面端消费的反向连接任务
    outbound: Mutex<Option<SwitchOutboundRequest>>,
}

impl SwitchRegistry {
    /// 登记一次切换期望（覆盖旧值）；UUID 或设备码非法时返回错误。
    pub fn register_expect(
        &self,
        peer_device_id: &str,
        uuid: &str,
        ttl: Duration,
    ) -> Result<(), String> {
        let peer_device_id = peer_device_id.trim();
        if peer_device_id.is_empty() {
            return Err("缺少对端设备码".to_string());
        }
        if !is_valid_switch_uuid(uuid) {
            return Err("切换 UUID 格式非法".to_string());
        }
        let mut guard = self.expect.lock().unwrap_or_else(|e| e.into_inner());
        *guard = Some(SwitchExpectation {
            peer_device_id: peer_device_id.to_string(),
            uuid: uuid.to_string(),
            expires_at: Instant::now() + ttl,
        });
        Ok(())
    }

    /// 校验并一次性消费切换期望：必须设备码与 UUID 都匹配且未过期。
    pub fn consume_expect(&self, peer_device_id: &str, uuid: &str) -> bool {
        self.consume_expect_at(peer_device_id, uuid, Instant::now())
    }

    /// 在指定时间点消费（便于单元测试验证 TTL）。
    pub fn consume_expect_at(&self, peer_device_id: &str, uuid: &str, now: Instant) -> bool {
        let mut guard = self.expect.lock().unwrap_or_else(|e| e.into_inner());
        let Some(expect) = guard.as_ref() else {
            return false;
        };
        if now >= expect.expires_at {
            *guard = None;
            return false;
        }
        if expect.peer_device_id == peer_device_id.trim() && expect.uuid == uuid {
            *guard = None;
            true
        } else {
            false
        }
    }

    /// 登记待桌面端回连的任务（覆盖未消费的旧任务）。
    pub fn set_outbound(&self, req: SwitchOutboundRequest) {
        *self.outbound.lock().unwrap_or_else(|e| e.into_inner()) = Some(req);
    }

    /// 取出并清空待回连任务（一次性）。
    pub fn take_outbound(&self) -> Option<SwitchOutboundRequest> {
        self.outbound
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take()
    }

    /// 清除尚未消费的回连任务（如切换被取消或连接已结束）。
    pub fn clear_outbound(&self) {
        *self.outbound.lock().unwrap_or_else(|e| e.into_inner()) = None;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use restdesk_protocol::generate_switch_uuid;

    #[test]
    fn 切换期望只能按对端设备码与_uuid_一次性消费() {
        let reg = SwitchRegistry::default();
        let uuid = generate_switch_uuid();
        assert!(
            reg.register_expect("peer-a", &uuid, SWITCH_UUID_TTL)
                .is_ok()
        );
        assert!(!reg.consume_expect("peer-b", &uuid));
        assert!(!reg.consume_expect("peer-a", &generate_switch_uuid()));
        assert!(reg.consume_expect("peer-a", &uuid));
        // 已消费后重放失败
        assert!(!reg.consume_expect("peer-a", &uuid));
    }

    #[test]
    fn 切换期望过期后失效且非法参数被拒绝() {
        let reg = SwitchRegistry::default();
        let uuid = generate_switch_uuid();
        assert!(reg.register_expect("", &uuid, SWITCH_UUID_TTL).is_err());
        assert!(
            reg.register_expect("peer-a", "not-a-uuid", SWITCH_UUID_TTL)
                .is_err()
        );
        reg.register_expect("peer-a", &uuid, Duration::from_millis(10))
            .unwrap();
        let later = Instant::now() + Duration::from_millis(50);
        assert!(!reg.consume_expect_at("peer-a", &uuid, later));
        // 过期项已被清理
        assert!(reg.take_outbound().is_none());
    }

    #[test]
    fn 待回连任务只能取出一次() {
        let reg = SwitchRegistry::default();
        let req = SwitchOutboundRequest {
            uuid: generate_switch_uuid(),
            target_addr: "192.168.1.10:21118".parse().unwrap(),
            peer_device_id: "peer-a".into(),
            peer_name: "PC-A".into(),
        };
        reg.set_outbound(req.clone());
        assert_eq!(reg.take_outbound(), Some(req));
        assert_eq!(reg.take_outbound(), None);
    }
}
