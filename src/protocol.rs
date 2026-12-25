//! Line-delimited JSON protocol between `fanctl` and `fand` over a Unix socket.

use serde::{Deserialize, Serialize};
use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::time::Duration;

const SOCKET_TIMEOUT: Duration = Duration::from_secs(10);

#[derive(Debug, Serialize, Deserialize)]
#[serde(tag = "cmd", rename_all = "kebab-case")]
pub enum Request {
    Status,
    ProfileList,
    ProfileShow { name: String },
    ProfileSet { name: String },
    Reload,
    Restore,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct Response {
    pub ok: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub data: Option<ResponseData>,
}

impl Response {
    pub fn ok(data: ResponseData) -> Self {
        Self {
            ok: true,
            error: None,
            data: Some(data),
        }
    }

    pub fn err(msg: impl Into<String>) -> Self {
        Self {
            ok: false,
            error: Some(msg.into()),
            data: None,
        }
    }
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "kebab-case")]
pub enum ResponseData {
    Status(StatusInfo),
    Profiles {
        names: Vec<String>,
        active: Option<String>,
    },
    Profile(ProfileInfo),
    Message {
        text: String,
    },
}

impl ResponseData {
    pub fn message(text: impl Into<String>) -> Self {
        ResponseData::Message { text: text.into() }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StatusInfo {
    /// Currently active profile; None means control is paused (factory state restored).
    pub active_profile: Option<String>,
    /// Mode of the active profile ("auto" / "curve" / "dynamic"), if any.
    pub active_mode: Option<String>,
    pub manual_override: bool,
    /// "ac" or "battery".
    pub power: String,
    pub auto_switch: bool,
    pub ac_profile: String,
    pub battery_profile: String,
    /// EC 0xD4 fan mode byte.
    pub fan_mode: u8,
    /// EC 0xD2 shift mode byte.
    pub shift: u8,
    /// EC 0x68 realtime CPU temperature (°C).
    pub ec_cpu_temp: u8,
    /// EC 0x80 realtime GPU temperature (°C).
    pub ec_gpu_temp: u8,
    /// Highest coretemp reading (°C), if available.
    pub cpu_temp_core_max: Option<f32>,
    pub fan1_rpm: Option<u32>,
    pub fan2_rpm: Option<u32>,
    /// EC 0x71 CPU target duty (%).
    pub cpu_duty: u8,
    /// EC 0x89 GPU target duty (%).
    pub gpu_duty: u8,
    /// EC 0x72..0x78 speed table currently in EC memory.
    pub cpu_speeds: [u8; 7],
    /// EC 0x8A..0x90 speed table currently in EC memory.
    pub gpu_speeds: [u8; 7],
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ProfileInfo {
    pub name: String,
    /// "auto", "curve" or "dynamic".
    pub mode: String,
    /// Curve mode: 6 editable speed points for temps 50,57,64,70,76,82 °C.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cpu: Option<Vec<u8>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub gpu: Option<Vec<u8>>,
    /// Dynamic mode: [temperature °C, speed %] control points.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cpu_points: Option<Vec<[u8; 2]>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub gpu_points: Option<Vec<[u8; 2]>>,
    /// Dynamic mode deadband in percentage points.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub deadband: Option<u8>,
    /// Human-readable shift label when the profile overrides shift mode.
    pub shift: Option<String>,
    pub shift_raw: Option<u8>,
}

/// Send one request to the daemon and read its response.
pub fn roundtrip(socket: &Path, req: &Request) -> Result<Response, String> {
    let mut stream = UnixStream::connect(socket).map_err(|e| {
        format!(
            "无法连接守护进程 socket {}: {e}（fand 在运行吗？）",
            socket.display()
        )
    })?;
    stream.set_read_timeout(Some(SOCKET_TIMEOUT)).ok();
    stream.set_write_timeout(Some(SOCKET_TIMEOUT)).ok();

    let mut line = serde_json::to_string(req).map_err(|e| format!("序列化请求失败: {e}"))?;
    line.push('\n');
    stream
        .write_all(line.as_bytes())
        .map_err(|e| format!("发送请求失败: {e}"))?;

    let mut reader = BufReader::new(stream);
    let mut buf = String::new();
    reader
        .read_line(&mut buf)
        .map_err(|e| format!("读取响应失败: {e}"))?;
    if buf.trim().is_empty() {
        return Err("守护进程关闭了连接（没有响应）".to_string());
    }
    serde_json::from_str::<Response>(&buf)
        .map_err(|e| format!("解析响应失败: {e}（原始内容: {}）", buf.trim()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn request_wire_format() {
        assert_eq!(
            serde_json::to_string(&Request::Status).unwrap(),
            r#"{"cmd":"status"}"#
        );
        assert_eq!(
            serde_json::to_string(&Request::ProfileSet {
                name: "quiet".into()
            })
            .unwrap(),
            r#"{"cmd":"profile-set","name":"quiet"}"#
        );
        assert_eq!(
            serde_json::to_string(&Request::ProfileShow {
                name: "auto".into()
            })
            .unwrap(),
            r#"{"cmd":"profile-show","name":"auto"}"#
        );
        assert_eq!(
            serde_json::to_string(&Request::ProfileList).unwrap(),
            r#"{"cmd":"profile-list"}"#
        );
        assert_eq!(
            serde_json::to_string(&Request::Reload).unwrap(),
            r#"{"cmd":"reload"}"#
        );
        assert_eq!(
            serde_json::to_string(&Request::Restore).unwrap(),
            r#"{"cmd":"restore"}"#
        );
    }

    #[test]
    fn response_roundtrip() {
        let resp = Response {
            ok: true,
            error: None,
            data: Some(ResponseData::Profiles {
                names: vec!["auto".into(), "quiet".into()],
                active: Some("quiet".into()),
            }),
        };
        let wire = serde_json::to_string(&resp).unwrap();
        let back: Response = serde_json::from_str(&wire).unwrap();
        assert!(back.ok);
        match back.data.unwrap() {
            ResponseData::Profiles { names, active } => {
                assert_eq!(names, vec!["auto", "quiet"]);
                assert_eq!(active.as_deref(), Some("quiet"));
            }
            _ => panic!("wrong data kind"),
        }
    }

    #[test]
    fn status_roundtrip() {
        let st = StatusInfo {
            active_profile: Some("balanced".into()),
            active_mode: Some("curve".into()),
            manual_override: false,
            power: "ac".into(),
            auto_switch: true,
            ac_profile: "balanced".into(),
            battery_profile: "quiet".into(),
            fan_mode: 0x8D,
            shift: 0xC1,
            ec_cpu_temp: 63,
            ec_gpu_temp: 55,
            cpu_temp_core_max: Some(68.5),
            fan1_rpm: Some(3609),
            fan2_rpm: Some(3555),
            cpu_duty: 65,
            gpu_duty: 60,
            cpu_speeds: [25, 35, 45, 55, 70, 90, 100],
            gpu_speeds: [20, 30, 40, 55, 70, 90, 100],
        };
        let wire = serde_json::to_string(&st).unwrap();
        let back: StatusInfo = serde_json::from_str(&wire).unwrap();
        assert_eq!(back.fan_mode, 0x8D);
        assert_eq!(back.cpu_speeds, [25, 35, 45, 55, 70, 90, 100]);
        assert_eq!(back.fan1_rpm, Some(3609));
    }
}
