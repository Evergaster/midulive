//! Empaquetado FLV / AMF0 para RTMP y metadatos de la grabación.

use bytes::Bytes;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PacketKind {
    Audio,
    Video,
    Script,
}

impl PacketKind {
    pub fn tag_type(self) -> u8 {
        match self {
            PacketKind::Audio => 8,
            PacketKind::Video => 9,
            PacketKind::Script => 18,
        }
    }
}

/// Un paquete ya codificado, listo para enviar a N destinos sin copiar.
#[derive(Clone, Debug)]
pub struct MediaPacket {
    pub kind: PacketKind,
    pub ts_ms: u32,
    /// Cuerpo del tag FLV (idéntico al payload del mensaje RTMP).
    pub data: Bytes,
    pub keyframe: bool,
    /// Cabecera de secuencia (SPS/PPS, AudioSpecificConfig) o metadatos.
    pub header: bool,
    /// Pista de vídeo (Enhanced RTMP multipista). La 0 es la de siempre.
    /// En el audio, su frecuencia (ver `audio_track`).
    pub track: u8,
}

// ---------- AMF0 ----------

#[derive(Clone, Debug, PartialEq)]
pub enum Amf {
    Number(f64),
    Bool(bool),
    String(String),
    Object(Vec<(String, Amf)>),
    EcmaArray(Vec<(String, Amf)>),
    StrictArray(Vec<Amf>),
    Null,
    Undefined,
}

impl Amf {
    pub fn str(s: &str) -> Amf {
        Amf::String(s.to_string())
    }

    pub fn encode(&self, out: &mut Vec<u8>) {
        match self {
            Amf::Number(n) => {
                out.push(0x00);
                out.extend_from_slice(&n.to_be_bytes());
            }
            Amf::Bool(b) => {
                out.push(0x01);
                out.push(*b as u8);
            }
            Amf::String(s) => {
                if s.len() > 0xFFFF {
                    out.push(0x0C);
                    out.extend_from_slice(&(s.len() as u32).to_be_bytes());
                } else {
                    out.push(0x02);
                    out.extend_from_slice(&(s.len() as u16).to_be_bytes());
                }
                out.extend_from_slice(s.as_bytes());
            }
            Amf::Object(props) => {
                out.push(0x03);
                encode_props(props, out);
            }
            Amf::EcmaArray(props) => {
                out.push(0x08);
                out.extend_from_slice(&(props.len() as u32).to_be_bytes());
                encode_props(props, out);
            }
            Amf::StrictArray(items) => {
                out.push(0x0A);
                out.extend_from_slice(&(items.len() as u32).to_be_bytes());
                for item in items {
                    item.encode(out);
                }
            }
            Amf::Null => out.push(0x05),
            Amf::Undefined => out.push(0x06),
        }
    }

    pub fn as_str(&self) -> Option<&str> {
        match self {
            Amf::String(s) => Some(s),
            _ => None,
        }
    }

    pub fn as_f64(&self) -> Option<f64> {
        match self {
            Amf::Number(n) => Some(*n),
            _ => None,
        }
    }

    pub fn get(&self, key: &str) -> Option<&Amf> {
        match self {
            Amf::Object(props) | Amf::EcmaArray(props) => {
                props.iter().find(|(k, _)| k == key).map(|(_, v)| v)
            }
            _ => None,
        }
    }
}

fn encode_props(props: &[(String, Amf)], out: &mut Vec<u8>) {
    for (key, value) in props {
        out.extend_from_slice(&(key.len() as u16).to_be_bytes());
        out.extend_from_slice(key.as_bytes());
        value.encode(out);
    }
    out.extend_from_slice(&[0, 0, 9]);
}

/// Decodifica una secuencia de valores AMF0. Tolerante: se detiene ante datos inválidos.
pub fn amf_decode_all(mut data: &[u8]) -> Vec<Amf> {
    let mut values = Vec::new();
    while !data.is_empty() {
        match amf_decode(&mut data, 0) {
            Some(v) => values.push(v),
            None => break,
        }
    }
    values
}

fn take<'a>(data: &mut &'a [u8], n: usize) -> Option<&'a [u8]> {
    if data.len() < n {
        return None;
    }
    let (head, tail) = data.split_at(n);
    *data = tail;
    Some(head)
}

fn amf_decode(data: &mut &[u8], depth: u32) -> Option<Amf> {
    if depth > 16 {
        return None;
    }
    let marker = take(data, 1)?[0];
    Some(match marker {
        0x00 => Amf::Number(f64::from_be_bytes(take(data, 8)?.try_into().ok()?)),
        0x01 => Amf::Bool(take(data, 1)?[0] != 0),
        0x02 => {
            let len = u16::from_be_bytes(take(data, 2)?.try_into().ok()?) as usize;
            Amf::String(String::from_utf8_lossy(take(data, len)?).into_owned())
        }
        0x0C => {
            let len = u32::from_be_bytes(take(data, 4)?.try_into().ok()?) as usize;
            Amf::String(String::from_utf8_lossy(take(data, len)?).into_owned())
        }
        0x03 => Amf::Object(decode_props(data, depth)?),
        0x07 => {
            take(data, 2)?;
            Amf::Null
        }
        0x08 => {
            take(data, 4)?;
            Amf::EcmaArray(decode_props(data, depth)?)
        }
        0x0A => {
            let count = u32::from_be_bytes(take(data, 4)?.try_into().ok()?) as usize;
            let mut items = Vec::new();
            for _ in 0..count.min(4096) {
                items.push(amf_decode(data, depth + 1)?);
            }
            Amf::StrictArray(items)
        }
        0x05 => Amf::Null,
        0x06 | 0x0D => Amf::Undefined,
        0x0B => {
            take(data, 10)?;
            Amf::Null
        }
        0x0F => {
            let len = u32::from_be_bytes(take(data, 4)?.try_into().ok()?) as usize;
            Amf::String(String::from_utf8_lossy(take(data, len)?).into_owned())
        }
        0x10 => {
            let class_len = u16::from_be_bytes(take(data, 2)?.try_into().ok()?) as usize;
            take(data, class_len)?;
            Amf::Object(decode_props(data, depth)?)
        }
        _ => return None,
    })
}

fn decode_props(data: &mut &[u8], depth: u32) -> Option<Vec<(String, Amf)>> {
    let mut props = Vec::new();
    for _ in 0..4096 {
        let len = u16::from_be_bytes(take(data, 2)?.try_into().ok()?) as usize;
        if len == 0 && data.first() == Some(&0x09) {
            // Fin de objeto: 0x09.
            take(data, 1)?;
            return Some(props);
        }
        let key = String::from_utf8_lossy(take(data, len)?).into_owned();
        props.push((key, amf_decode(data, depth + 1)?));
    }
    None
}

// ---------- Cuerpos de tag ----------

pub struct StreamInfo {
    pub width: u32,
    pub height: u32,
    pub fps: u32,
    pub video_kbps: u32,
    pub audio_kbps: u32,
    pub hevc: bool,
}

pub fn metadata_packet(info: &StreamInfo) -> MediaPacket {
    let mut body = Vec::with_capacity(512);
    Amf::str("@setDataFrame").encode(&mut body);
    body.extend_from_slice(&metadata_body(info));
    MediaPacket { kind: PacketKind::Script, ts_ms: 0, data: body.into(), keyframe: false, header: true, track: 0 }
}

/// `onMetaData` + array, sin el prefijo `@setDataFrame` (formato de archivo FLV).
pub fn metadata_body(info: &StreamInfo) -> Vec<u8> {
    let mut body = Vec::with_capacity(512);
    Amf::str("onMetaData").encode(&mut body);
    let video_codec = if info.hevc {
        // FourCC 'hvc1' como número (Enhanced RTMP).
        Amf::Number(u32::from_be_bytes(*b"hvc1") as f64)
    } else {
        Amf::Number(7.0)
    };
    Amf::EcmaArray(vec![
        ("duration".into(), Amf::Number(0.0)),
        ("width".into(), Amf::Number(info.width as f64)),
        ("height".into(), Amf::Number(info.height as f64)),
        ("videodatarate".into(), Amf::Number(info.video_kbps as f64)),
        ("framerate".into(), Amf::Number(info.fps as f64)),
        ("videocodecid".into(), video_codec),
        ("audiodatarate".into(), Amf::Number(info.audio_kbps as f64)),
        ("audiosamplerate".into(), Amf::Number(48000.0)),
        ("audiosamplesize".into(), Amf::Number(16.0)),
        ("stereo".into(), Amf::Bool(true)),
        ("audiocodecid".into(), Amf::Number(10.0)),
        ("encoder".into(), Amf::str("Midulive")),
    ])
    .encode(&mut body);
    body
}

/// Cabecera de secuencia de vídeo. `config` es un AVCDecoderConfigurationRecord
/// o un HEVCDecoderConfigurationRecord.
pub fn video_sequence_header_track(config: &[u8], hevc: bool, track: u8) -> MediaPacket {
    let mut body = Vec::with_capacity(config.len() + 8);
    if track > 0 {
        body.push(EX_HEADER | KEYFRAME | PACKET_MULTITRACK);
        body.push(ONE_TRACK | PACKET_SEQUENCE_START);
        body.extend_from_slice(fourcc(hevc));
        body.push(track);
    } else if hevc {
        body.push(EX_HEADER | KEYFRAME | PACKET_SEQUENCE_START);
        body.extend_from_slice(b"hvc1");
    } else {
        body.extend_from_slice(&[0x17, 0x00, 0, 0, 0]);
    }
    body.extend_from_slice(config);
    MediaPacket { kind: PacketKind::Video, ts_ms: 0, data: body.into(), keyframe: true, header: true, track }
}

// Enhanced RTMP: cabecera extendida de vídeo.
const EX_HEADER: u8 = 0x80;
const KEYFRAME: u8 = 1 << 4;
const INTER_FRAME: u8 = 2 << 4;
const PACKET_SEQUENCE_START: u8 = 0;
const PACKET_CODED_FRAMES: u8 = 1;
/// Frames sin desfase de composición (sin los 3 bytes de CTS).
const PACKET_CODED_FRAMES_X: u8 = 3;
const PACKET_MULTITRACK: u8 = 6;
const ONE_TRACK: u8 = 0x00;

fn fourcc(hevc: bool) -> &'static [u8; 4] {
    if hevc { b"hvc1" } else { b"avc1" }
}

/// Frame de vídeo. `nalus` va en formato AVCC/HVCC (prefijos de longitud de 4 bytes).
#[cfg(test)]
pub fn video_frame(nalus: &[u8], keyframe: bool, ts_ms: u32, cts_ms: i32, hevc: bool) -> MediaPacket {
    video_frame_track(nalus.len(), keyframe, ts_ms, cts_ms, hevc, 0, |dst| {
        dst.extend_from_slice(nalus);
        true
    })
    .expect("fill never fails")
}

/// Rellena el payload directamente en el paquete que compartirán todos los destinos.
/// `fill` debe añadir exactamente `len` bytes al final del cuerpo (sin rellenarlo
/// antes con ceros: se copia una sola vez desde VideoToolbox).
pub fn video_frame_track(
    len: usize,
    keyframe: bool,
    ts_ms: u32,
    cts_ms: i32,
    hevc: bool,
    track: u8,
    fill: impl FnOnce(&mut Vec<u8>) -> bool,
) -> Option<MediaPacket> {
    let total_cap = len.checked_add(10)?;
    if total_cap > 0xFF_FFFF {
        return None;
    }
    let mut body = Vec::with_capacity(total_cap);
    let frame_type = if keyframe { KEYFRAME } else { INTER_FRAME };
    let cts = cts_ms.clamp(-0x80_0000, 0x7F_FFFF).to_be_bytes();
    if track > 0 {
        // Sin desfase de composición, «frames X» (Enhanced RTMP): sin los 3 bytes de CTS.
        let packet = if cts_ms == 0 { PACKET_CODED_FRAMES_X } else { PACKET_CODED_FRAMES };
        body.push(EX_HEADER | frame_type | PACKET_MULTITRACK);
        body.push(ONE_TRACK | packet);
        body.extend_from_slice(fourcc(hevc));
        body.push(track);
        if packet == PACKET_CODED_FRAMES {
            body.extend_from_slice(&cts[1..4]);
        }
    } else if hevc {
        body.push(EX_HEADER | frame_type | PACKET_CODED_FRAMES);
        body.extend_from_slice(b"hvc1");
        body.extend_from_slice(&cts[1..4]);
    } else {
        body.push(frame_type | 7);
        body.push(0x01);
        body.extend_from_slice(&cts[1..4]);
    }
    let header_len = body.len();
    if !fill(&mut body) || body.len() != header_len + len {
        return None;
    }
    Some(MediaPacket { kind: PacketKind::Video, ts_ms, data: body.into(), keyframe, header: false, track })
}

/// AudioSpecificConfig para AAC-LC 48 kHz estéreo.
pub const AAC_LC_48K_STEREO_ASC: [u8; 2] = [0x11, 0x90];

/// Marca (en `MediaPacket::track`) de las pistas separadas que solo van a la
/// grabación multipista: `STEM_TRACK_BASE + i` es la pista separada `i` (en el
/// orden que fija `Mixer::start_stems`). Los destinos RTMP no las reciben nunca.
pub const STEM_TRACK_BASE: u8 = 16;

const AAC_LC_44K_STEREO_ASC: [u8; 2] = [0x12, 0x10];

pub fn audio_sequence_header() -> MediaPacket {
    const BODY: &[u8] = &[0xAF, 0x00, AAC_LC_48K_STEREO_ASC[0], AAC_LC_48K_STEREO_ASC[1]];
    MediaPacket { kind: PacketKind::Audio, ts_ms: 0, data: Bytes::from_static(BODY), keyframe: false, header: true, track: 0 }
}

/// Marca (en `MediaPacket::track`) de los paquetes de audio a `rate` Hz: 0 a
/// 48 kHz, que es lo que reciben casi todos los destinos y la grabación.
pub fn audio_track(rate: u32) -> u8 {
    u8::from(rate == 44_100)
}

/// Adapta una cabecera (AAC o `onMetaData`, siempre a 48 kHz) a un destino que
/// recibe el audio a `rate` Hz.
pub fn header_at_rate(pkt: MediaPacket, rate: u32) -> MediaPacket {
    if audio_track(rate) == 0 || !pkt.header {
        return pkt;
    }
    let data = match pkt.kind {
        PacketKind::Video => return pkt,
        PacketKind::Audio => {
            const BODY: &[u8] = &[0xAF, 0x00, AAC_LC_44K_STEREO_ASC[0], AAC_LC_44K_STEREO_ASC[1]];
            Bytes::from_static(BODY)
        }
        PacketKind::Script => {
            let mut body = Vec::with_capacity(pkt.data.len());
            for mut value in amf_decode_all(&pkt.data) {
                if let Amf::EcmaArray(props) = &mut value {
                    for (_, v) in props.iter_mut().filter(|(k, _)| k == "audiosamplerate") {
                        *v = Amf::Number(f64::from(rate));
                    }
                }
                value.encode(&mut body);
            }
            body.into()
        }
    };
    MediaPacket { data, ..pkt }
}

#[cfg(test)]
pub fn audio_frame(aac: &[u8], ts_ms: u32) -> MediaPacket {
    audio_frame_track(aac, ts_ms, 0)
}

pub fn audio_frame_track(aac: &[u8], ts_ms: u32, track: u8) -> MediaPacket {
    let mut body = Vec::with_capacity(aac.len() + 2);
    body.extend_from_slice(&[0xAF, 0x01]);
    body.extend_from_slice(aac);
    MediaPacket { kind: PacketKind::Audio, ts_ms, data: body.into(), keyframe: false, header: false, track }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn amf_roundtrip() {
        let values = vec![
            Amf::str("connect"),
            Amf::Number(1.0),
            Amf::Object(vec![
                ("app".into(), Amf::str("live2")),
                ("ok".into(), Amf::Bool(true)),
                ("list".into(), Amf::StrictArray(vec![Amf::str("hvc1"), Amf::Null])),
            ]),
            Amf::Null,
            Amf::EcmaArray(vec![("width".into(), Amf::Number(1920.0))]),
        ];
        let mut bytes = Vec::new();
        for v in &values {
            v.encode(&mut bytes);
        }
        assert_eq!(amf_decode_all(&bytes), values);
    }

    #[test]
    fn amf_decode_truncated_is_safe() {
        let mut bytes = Vec::new();
        Amf::Object(vec![("code".into(), Amf::str("NetStream.Publish.Start"))]).encode(&mut bytes);
        for cut in 0..bytes.len() {
            let _ = amf_decode_all(&bytes[..cut]);
        }
    }

    #[test]
    fn h264_frame_layout() {
        let pkt = video_frame(&[0, 0, 0, 1, 0x65], true, 40, 0, false);
        assert_eq!(&pkt.data[..5], &[0x17, 1, 0, 0, 0]);
        let pkt = video_frame(&[0, 0, 0, 1, 0x41], false, 80, 33, false);
        assert_eq!(&pkt.data[..5], &[0x27, 1, 0, 0, 33]);
    }

    /// Formato multipista de la especificación Enhanced RTMP v2 (github.com/veovera/enhanced-rtmp).
    #[test]
    fn multitrack_layout() {
        let config = [1, 2, 3];
        // Pista 0: sin cambios (H.264 clásico y HEVC con cabecera extendida).
        assert_eq!(&video_sequence_header_track(&config, false, 0).data[..5], &[0x17, 0, 0, 0, 0]);
        assert_eq!(&video_sequence_header_track(&config, true, 0).data[..5], &[0x90, b'h', b'v', b'c', b'1']);
        // Pista 2, HEVC: ex-header | keyframe | multitrack, una pista | SequenceStart, FourCC, id.
        let pkt = video_sequence_header_track(&config, true, 2);
        assert_eq!(&pkt.data[..], &[0x96, 0x00, b'h', b'v', b'c', b'1', 2, 1, 2, 3]);
        assert_eq!(pkt.track, 2);
        // Frame sin CTS: «frames X», sin los 3 bytes de desfase.
        let pkt = video_frame_track(2, false, 40, 0, false, 1, |d| {
            d.extend_from_slice(&[9, 9]);
            true
        })
        .unwrap();
        assert_eq!(&pkt.data[..], &[0xA6, 0x03, b'a', b'v', b'c', b'1', 1, 9, 9]);
        // Con CTS: «coded frames» y desfase de 24 bits.
        let pkt = video_frame_track(1, true, 40, 33, true, 3, |d| {
            d.push(7);
            true
        })
        .unwrap();
        assert_eq!(&pkt.data[..], &[0x96, 0x01, b'h', b'v', b'c', b'1', 3, 0, 0, 33, 7]);
    }
}
