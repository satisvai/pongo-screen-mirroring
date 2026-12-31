use std::io::Read;

pub const SCRCPY_VERSION: &str = "5.2";
pub const SC_CODEC_ID_H264: u32 = 0x6832_3634;

pub const SC_PACKET_FLAG_CONFIG: u64 = 1u64 << 62;
pub const SC_PACKET_FLAG_KEY_FRAME: u64 = 1u64 << 61;
pub const SC_PACKET_PTS_MASK: u64 = SC_PACKET_FLAG_KEY_FRAME - 1;
pub const SC_POINTER_ID_GENERIC_FINGER: u64 = u64::MAX - 1;

pub const AKEY_EVENT_ACTION_DOWN: u8 = 0;
pub const AKEY_EVENT_ACTION_UP: u8 = 1;

pub const AMOTION_EVENT_ACTION_DOWN: u8 = 0;
pub const AMOTION_EVENT_ACTION_UP: u8 = 1;
pub const AMOTION_EVENT_ACTION_MOVE: u8 = 2;

pub const AKEYCODE_HOME: u32 = 3;
pub const AKEYCODE_BACK: u32 = 4;
pub const AKEYCODE_POWER: u32 = 26;
pub const AKEYCODE_DEL: u32 = 67;
pub const AKEYCODE_ENTER: u32 = 66;
pub const AKEYCODE_APP_SWITCH: u32 = 187;

const INJECT_TEXT_MAX_BYTES: usize = 300;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StreamProfile {
    pub max_size: u32,
    pub max_fps: u32,
    pub bit_rate: u32,
    pub baseline_profile: bool,
}

impl Default for StreamProfile {
    fn default() -> Self {
        Self {
            max_size: 360,
            max_fps: 10,
            bit_rate: 400_000,
            baseline_profile: false,
        }
    }
}

impl StreamProfile {
    pub fn focus() -> Self {
        Self {
            max_size: 720,
            max_fps: 30,
            bit_rate: 2_000_000,
            baseline_profile: false,
        }
    }
}

#[derive(Debug, Clone)]
pub struct VideoHandshake {
    pub device_name: String,
    pub codec_id: u32,
}

impl VideoHandshake {
    pub fn read_after_dummy<R: Read>(reader: &mut R) -> Result<Self, String> {
        let mut name_buf = [0u8; 64];
        reader
            .read_exact(&mut name_buf)
            .map_err(|e| format!("Failed reading device name: {e}"))?;
        let name_end = name_buf
            .iter()
            .position(|&b| b == 0)
            .unwrap_or(name_buf.len());
        let device_name = String::from_utf8_lossy(&name_buf[..name_end])
            .trim()
            .to_string();

        let mut codec_buf = [0u8; 4];
        reader
            .read_exact(&mut codec_buf)
            .map_err(|e| format!("Failed reading codec id: {e}"))?;
        let codec_id = u32::from_be_bytes(codec_buf);

        Ok(Self {
            device_name,
            codec_id,
        })
    }

    pub fn verify_h264(&self) -> Result<(), String> {
        if self.codec_id != SC_CODEC_ID_H264 {
            return Err(format!("Unexpected codec id: 0x{:08x}", self.codec_id));
        }
        Ok(())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VideoPacket {
    Session {
        width: u32,
        height: u32,
        client_resized: bool,
    },
    Media {
        pts: u64,
        is_config: bool,
        is_keyframe: bool,
        size: u32,
    },
}

impl VideoPacket {
    pub fn parse(buf: &[u8; 12]) -> Self {
        if (buf[0] & 0x80) != 0 {
            let width = u32::from_be_bytes([buf[4], buf[5], buf[6], buf[7]]);
            let height = u32::from_be_bytes([buf[8], buf[9], buf[10], buf[11]]);
            let client_resized = (buf[3] & 1) != 0;
            return Self::Session {
                width,
                height,
                client_resized,
            };
        }

        let pts_flags = u64::from_be_bytes([
            buf[0], buf[1], buf[2], buf[3], buf[4], buf[5], buf[6], buf[7],
        ]);
        let size = u32::from_be_bytes([buf[8], buf[9], buf[10], buf[11]]);
        let is_config = (pts_flags & SC_PACKET_FLAG_CONFIG) != 0;
        let is_keyframe = (pts_flags & SC_PACKET_FLAG_KEY_FRAME) != 0;
        let pts = if is_config {
            0
        } else {
            pts_flags & SC_PACKET_PTS_MASK
        };

        Self::Media {
            pts,
            is_config,
            is_keyframe,
            size,
        }
    }
}

#[derive(Debug, Clone)]
pub enum ControlMsg {
    InjectKeycode {
        action: u8,
        keycode: u32,
        repeat: u32,
        metastate: u32,
    },
    InjectText(String),
    InjectTouch {
        action: u8,
        pointer_id: u64,
        x: i32,
        y: i32,
        width: u16,
        height: u16,
        pressure: f32,
        action_button: u32,
        buttons: u32,
    },
    InjectScroll {
        x: i32,
        y: i32,
        width: u16,
        height: u16,
        hscroll: f32,
        vscroll: f32,
        buttons: u32,
    },
    BackOrScreenOn {
        action: u8,
    },
    SetDisplayPower(bool),
    RotateDevice,
    ResetVideo,
}

impl ControlMsg {
    pub fn serialize(&self) -> Vec<u8> {
        match self {
            Self::InjectKeycode {
                action,
                keycode,
                repeat,
                metastate,
            } => {
                let mut buf = Vec::with_capacity(14);
                buf.push(0);
                buf.push(*action);
                buf.extend_from_slice(&keycode.to_be_bytes());
                buf.extend_from_slice(&repeat.to_be_bytes());
                buf.extend_from_slice(&metastate.to_be_bytes());
                buf
            }
            Self::InjectText(text) => {
                let truncated = truncate_utf8_bytes(text, INJECT_TEXT_MAX_BYTES);
                let mut buf = Vec::with_capacity(5 + truncated.len());
                buf.push(1);
                buf.extend_from_slice(&(truncated.len() as u32).to_be_bytes());
                buf.extend_from_slice(truncated);
                buf
            }
            Self::InjectTouch {
                action,
                pointer_id,
                x,
                y,
                width,
                height,
                pressure,
                action_button,
                buttons,
            } => {
                let mut buf = Vec::with_capacity(32);
                buf.push(2);
                buf.push(*action);
                buf.extend_from_slice(&pointer_id.to_be_bytes());
                write_position(&mut buf, *x, *y, *width, *height);
                buf.extend_from_slice(&float_to_u16fp(*pressure).to_be_bytes());
                buf.extend_from_slice(&action_button.to_be_bytes());
                buf.extend_from_slice(&buttons.to_be_bytes());
                buf
            }
            Self::InjectScroll {
                x,
                y,
                width,
                height,
                hscroll,
                vscroll,
                buttons,
            } => {
                // v5.2 expects scroll deltas in [-16, 16], normalized to [-1, 1] for i16 fixed point.
                let mut buf = Vec::with_capacity(21);
                buf.push(3);
                write_position(&mut buf, *x, *y, *width, *height);
                buf.extend_from_slice(&float_to_i16fp(*hscroll / 16.0).to_be_bytes());
                buf.extend_from_slice(&float_to_i16fp(*vscroll / 16.0).to_be_bytes());
                buf.extend_from_slice(&buttons.to_be_bytes());
                buf
            }
            Self::BackOrScreenOn { action } => vec![4, *action],
            Self::SetDisplayPower(on) => vec![10, u8::from(*on)],
            Self::RotateDevice => vec![11],
            Self::ResetVideo => vec![17],
        }
    }

    pub fn key_tap(keycode: u32) -> [Self; 2] {
        [
            Self::InjectKeycode {
                action: AKEY_EVENT_ACTION_DOWN,
                keycode,
                repeat: 0,
                metastate: 0,
            },
            Self::InjectKeycode {
                action: AKEY_EVENT_ACTION_UP,
                keycode,
                repeat: 0,
                metastate: 0,
            },
        ]
    }
}

fn write_position(buf: &mut Vec<u8>, x: i32, y: i32, width: u16, height: u16) {
    buf.extend_from_slice(&x.to_be_bytes());
    buf.extend_from_slice(&y.to_be_bytes());
    buf.extend_from_slice(&width.to_be_bytes());
    buf.extend_from_slice(&height.to_be_bytes());
}

fn float_to_u16fp(value: f32) -> u16 {
    if value <= 0.0 {
        return 0;
    }
    if value >= 1.0 {
        return u16::MAX;
    }
    (value * 65536.0).min(u16::MAX as f32) as u16
}

fn float_to_i16fp(value: f32) -> i16 {
    let clamped = value.clamp(-1.0, 1.0);
    let scaled = clamped * 32768.0;
    if scaled >= i16::MAX as f32 {
        i16::MAX
    } else if scaled <= i16::MIN as f32 {
        i16::MIN
    } else {
        scaled as i16
    }
}

fn truncate_utf8_bytes(input: &str, max_bytes: usize) -> &[u8] {
    if input.len() <= max_bytes {
        return input.as_bytes();
    }
    let mut end = max_bytes;
    while !input.is_char_boundary(end) {
        end -= 1;
    }
    &input.as_bytes()[..end]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn packet_header_v5_2_session_and_media() {
        let mut session_buf = [0u8; 12];
        session_buf[0] = 0x80;
        session_buf[3] = 0x01;
        session_buf[4..8].copy_from_slice(&164u32.to_be_bytes());
        session_buf[8..12].copy_from_slice(&360u32.to_be_bytes());
        assert_eq!(
            VideoPacket::parse(&session_buf),
            VideoPacket::Session {
                width: 164,
                height: 360,
                client_resized: true,
            }
        );

        let pts_config = SC_PACKET_FLAG_CONFIG | 12345;
        let mut buf = [0u8; 12];
        buf[..8].copy_from_slice(&pts_config.to_be_bytes());
        buf[8..].copy_from_slice(&31u32.to_be_bytes());
        assert_eq!(
            VideoPacket::parse(&buf),
            VideoPacket::Media {
                pts: 0,
                is_config: true,
                is_keyframe: false,
                size: 31,
            }
        );

        let pts_key = SC_PACKET_FLAG_KEY_FRAME | 99_000;
        buf[..8].copy_from_slice(&pts_key.to_be_bytes());
        buf[8..].copy_from_slice(&4096u32.to_be_bytes());
        assert_eq!(
            VideoPacket::parse(&buf),
            VideoPacket::Media {
                pts: 99_000,
                is_config: false,
                is_keyframe: true,
                size: 4096,
            }
        );
    }

    #[test]
    fn control_msg_layouts_match_v5_2() {
        let key = ControlMsg::InjectKeycode {
            action: AKEY_EVENT_ACTION_DOWN,
            keycode: AKEYCODE_BACK,
            repeat: 0,
            metastate: 0,
        }
        .serialize();
        assert_eq!(key.len(), 14);
        assert_eq!(key[0], 0);
        assert_eq!(key[1], 0);
        assert_eq!(&key[2..6], &4u32.to_be_bytes());

        let text = ControlMsg::InjectText("halo".to_string()).serialize();
        assert_eq!(text.len(), 9);
        assert_eq!(text[0], 1);
        assert_eq!(&text[1..5], &4u32.to_be_bytes());
        assert_eq!(&text[5..], b"halo");

        let long_text = ControlMsg::InjectText("é".repeat(200)).serialize();
        assert_eq!(long_text[0], 1);
        let len = u32::from_be_bytes([long_text[1], long_text[2], long_text[3], long_text[4]]);
        assert!(len <= 300);
        assert!(std::str::from_utf8(&long_text[5..]).is_ok());

        let touch = ControlMsg::InjectTouch {
            action: AMOTION_EVENT_ACTION_DOWN,
            pointer_id: SC_POINTER_ID_GENERIC_FINGER,
            x: 100,
            y: 250,
            width: 360,
            height: 800,
            pressure: 1.0,
            action_button: 0,
            buttons: 0,
        }
        .serialize();
        assert_eq!(touch.len(), 32);
        assert_eq!(touch[0], 2);
        assert_eq!(&touch[2..10], &SC_POINTER_ID_GENERIC_FINGER.to_be_bytes());
        assert_eq!(&touch[10..14], &100i32.to_be_bytes());
        assert_eq!(&touch[14..18], &250i32.to_be_bytes());
        assert_eq!(&touch[18..20], &360u16.to_be_bytes());
        assert_eq!(&touch[20..22], &800u16.to_be_bytes());
        assert_eq!(&touch[22..24], &0xFFFFu16.to_be_bytes());

        let scroll = ControlMsg::InjectScroll {
            x: 50,
            y: 60,
            width: 360,
            height: 800,
            hscroll: 0.0,
            vscroll: 16.0,
            buttons: 0,
        }
        .serialize();
        assert_eq!(scroll.len(), 21);
        assert_eq!(scroll[0], 3);
        assert_eq!(&scroll[15..17], &i16::MAX.to_be_bytes());

        assert_eq!(ControlMsg::BackOrScreenOn { action: 0 }.serialize(), vec![4, 0]);
        assert_eq!(ControlMsg::SetDisplayPower(false).serialize(), vec![10, 0]);
        assert_eq!(ControlMsg::SetDisplayPower(true).serialize(), vec![10, 1]);
        assert_eq!(ControlMsg::RotateDevice.serialize(), vec![11]);
        assert_eq!(ControlMsg::ResetVideo.serialize(), vec![17]);
    }

    #[test]
    fn handshake_reads_68_bytes_after_dummy() {
        let mut raw = [0u8; 68];
        raw[..10].copy_from_slice(b"TECNO CN7c");
        raw[64..68].copy_from_slice(&SC_CODEC_ID_H264.to_be_bytes());
        let mut slice = &raw[..];
        let hs = VideoHandshake::read_after_dummy(&mut slice).unwrap();
        assert_eq!(hs.device_name, "TECNO CN7c");
        hs.verify_h264().unwrap();
    }
}
