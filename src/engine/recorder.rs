//! Grabación local en MP4 nativo, con codificador dedicado de alta calidad
//! o reutilizando el flujo codificado del directo.

use super::flv::{AAC_LC_48K_STEREO_ASC, MediaPacket, PacketKind, StreamInfo, STEM_TRACK_BASE};
use super::output::{Headers, OutputWorkers};
use crate::i18n::tr;
use anyhow::{Context, Result};
use crossbeam_channel::{Sender, bounded};
use parking_lot::Mutex;
use std::fs::File;
use std::io::{BufWriter, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

/// Huecos reservados para cabeceras y audio cuando el disco va lento: el vídeo
/// que no es keyframe se descarta antes de llenar del todo el canal.
const RECORD_QUEUE_CAPACITY: usize = 4096;
const RECORD_VIDEO_HEADROOM: usize = 32;

#[derive(Default)]
struct RecorderDelivery {
    pending_headers: std::collections::VecDeque<MediaPacket>,
    /// Se perdió vídeo con la cola llena (disco atascado): los frames que
    /// dependen de él se descartan hasta el siguiente keyframe.
    awaiting_keyframe: bool,
    last_keyframe_req: Option<std::time::Instant>,
}

impl RecorderDelivery {
    fn flush_headers(&mut self, tx: &Sender<MediaPacket>) -> std::result::Result<(), crossbeam_channel::TrySendError<MediaPacket>> {
        while let Some(header) = self.pending_headers.front() {
            tx.try_send(header.clone())?;
            self.pending_headers.pop_front();
        }
        Ok(())
    }
}

pub struct Recorder {
    tx: Sender<MediaPacket>,
    pub path: PathBuf,
    pub bytes: Arc<AtomicU64>,
    pub error: Arc<Mutex<Option<String>>>,
    pub dropped: AtomicU64,
    delivery: Arc<Mutex<RecorderDelivery>>,
    /// Número de pistas separadas (sin contar la mezcla final). Los paquetes
    /// con `pkt.track = STEM_TRACK_BASE + i` van a la pista `i + 1`.
    stems: usize,
}

impl Recorder {
    pub fn start(
        dir: &str,
        info: StreamInfo,
        headers: Headers,
        request_keyframe: super::video_encoder::KeyframeRequester,
        workers: &OutputWorkers,
        stem_names: &[String],
    ) -> Result<Self> {
        std::fs::create_dir_all(dir).with_context(|| trf!("No se pudo crear la carpeta {dir}", "Could not create the folder {dir}"))?;
        let dir_path = Path::new(dir);
        check_free_space(dir_path)?;
        let path = unique_path(dir_path, "mp4");
        let file = File::create(&path).with_context(|| trf!("No se pudo crear {}", "Could not create {}", path.display()))?;
        let writer = BufWriter::with_capacity(1 << 20, file);
        let mut names = Vec::with_capacity(1 + stem_names.len());
        names.push("Final Mix".to_string());
        names.extend(stem_names.iter().cloned());
        let mut container = Mp4Writer::with_audio_tracks(writer, &info, names)?;
        let (tx, rx) = bounded::<MediaPacket>(RECORD_QUEUE_CAPACITY);
        let bytes = Arc::new(AtomicU64::new(0));
        let error = Arc::new(Mutex::new(None));
        let delivery = Arc::new(Mutex::new(RecorderDelivery::default()));
        let (bytes2, error2, delivery2) = (bytes.clone(), error.clone(), delivery.clone());
        let space_dir = PathBuf::from(dir);
        let worker = std::thread::Builder::new()
            .name("midulive-record".into())
            .spawn(move || {
                let mut state = Rebase::default();
                let mut next_space_check = std::time::Instant::now();
                let mut last_checkpoint = std::time::Instant::now();
                let mut run = || -> std::io::Result<()> {
                    for pkt in headers.video.iter().filter(|p| p.track == 0).chain(&headers.audio) {
                        state.feed(pkt, &mut container)?;
                    }
                    while let Ok(pkt) = rx.recv() {
                        state.feed(&pkt, &mut container)?;
                        bytes2.store(container.bytes_written(), Ordering::Relaxed);
                        let now = std::time::Instant::now();
                        if rx.len() <= RECORD_QUEUE_CAPACITY / 4 {
                            let ask = {
                                let mut d = delivery2.lock();
                                if d.awaiting_keyframe
                                    && d.last_keyframe_req.is_none_or(|t| {
                                        now.saturating_duration_since(t) >= std::time::Duration::from_secs(1)
                                    })
                                {
                                    d.last_keyframe_req = Some(now);
                                    true
                                } else {
                                    false
                                }
                            };
                            if ask {
                                // Con el codificador del directo, uno forzado lo pagarían los espectadores.
                                request_keyframe(Some(0), super::video_encoder::KeyframeNeed::Recovery);
                            }
                        }
                        if now >= next_space_check {
                            next_space_check = now + SPACE_CHECK_INTERVAL;
                            check_free_space(&space_dir)?;
                        }
                        if container.checkpoint_due(now.saturating_duration_since(last_checkpoint)) {
                            last_checkpoint = now;
                            container.checkpoint()?;
                        }
                    }
                    Ok(())
                };
                // Aunque falle la escritura, se intenta cerrar el MP4: sin el índice
                // final (moov) no se podría abrir nada de lo grabado.
                let result = run();
                let finished = container.finish();
                if let Err(e) = result.and(finished) {
                    log::error!("Grabación detenida: {e}");
                    *error2.lock() = Some(e.to_string());
                }
            })
            .context(tr("No se pudo iniciar el hilo de grabación", "Could not start the recording thread"))?;
        workers.track(worker);
        Ok(Self { tx, path, bytes, error, dropped: AtomicU64::new(0), delivery, stems: stem_names.len() })
    }

    pub fn push(&self, pkt: &MediaPacket) {
        if pkt.track != 0 || pkt.kind == PacketKind::Script {
            return;
        }
        let mut delivery = self.delivery.lock();
        if pkt.header {
            if delivery.flush_headers(&self.tx).is_err() || self.tx.try_send(pkt.clone()).is_err() {
                delivery.pending_headers.retain(|h| h.kind != pkt.kind || h.track != pkt.track);
                delivery.pending_headers.push_back(pkt.clone());
            }
            return;
        }
        let video_frame = pkt.kind == PacketKind::Video;
        if video_frame && !pkt.keyframe && delivery.awaiting_keyframe {
            self.dropped.fetch_add(1, Ordering::Relaxed);
            return;
        }
        if delivery.flush_headers(&self.tx).is_err() {
            self.dropped.fetch_add(1, Ordering::Relaxed);
            if video_frame {
                delivery.awaiting_keyframe = true;
            }
            return;
        }
        let video_limit = self.tx.capacity().map_or(usize::MAX, |cap| {
            if cap > RECORD_VIDEO_HEADROOM * 2 { cap - RECORD_VIDEO_HEADROOM } else { cap }
        });
        if video_frame && !pkt.keyframe && self.tx.len() >= video_limit {
            self.dropped.fetch_add(1, Ordering::Relaxed);
            delivery.awaiting_keyframe = true;
            return;
        }
        match self.tx.try_send(pkt.clone()) {
            Ok(()) if video_frame && pkt.keyframe => {
                delivery.awaiting_keyframe = false;
                delivery.last_keyframe_req = None;
            }
            Ok(()) => {}
            Err(_) => {
                self.dropped.fetch_add(1, Ordering::Relaxed);
                if video_frame {
                    delivery.awaiting_keyframe = true;
                }
            }
        }
    }

    /// Pista de audio separada de la grabación multipista (`stem` = posición en
    /// `start_stems`). Solo acepta audio ya codificado a 48 kHz; la cabecera AAC
    /// es la misma para todas las pistas y se ignora.
    pub fn push_stem(&self, stem: usize, pkt: &MediaPacket) {
        if pkt.kind != PacketKind::Audio || stem >= self.stems {
            return;
        }
        if pkt.header {
            return;
        }
        let mut pkt = pkt.clone();
        pkt.track = STEM_TRACK_BASE + stem as u8;
        if self.tx.try_send(pkt).is_err() {
            self.dropped.fetch_add(1, Ordering::Relaxed);
        }
    }
}

/// Con menos espacio libre que esto se cierra la grabación (aún cabe su índice
/// y el sistema, y el directo, siguen funcionando con el disco sin llenar).
const MIN_FREE_BYTES: u64 = 2 * 1024 * 1024 * 1024;
const SPACE_CHECK_INTERVAL: std::time::Duration = std::time::Duration::from_secs(5);

fn check_free_space(dir: &Path) -> std::io::Result<()> {
    let Ok(stats) = rustix::fs::statvfs(dir) else { return Ok(()) };
    let free = stats.f_bavail.saturating_mul(stats.f_frsize);
    if free < MIN_FREE_BYTES {
        let gb = free as f64 / 1e9;
        return Err(std::io::Error::other(trf!(
            "Queda poco espacio en el disco ({gb:.1} GB): grabación cerrada",
            "Low disk space ({gb:.1} GB): recording closed"
        )));
    }
    Ok(())
}

fn unique_path(dir: &Path, ext: &str) -> PathBuf {
    let stamp = local_timestamp();
    let mut path = dir.join(format!("Midulive {stamp}.{ext}"));
    let mut n = 2;
    while path.exists() {
        path = dir.join(format!("Midulive {stamp} ({n}).{ext}"));
        n += 1;
    }
    path
}

fn local_timestamp() -> String {
    chrono::Local::now().format("%Y-%m-%d %H-%M-%S").to_string()
}

/// Espera al primer keyframe y rebasa los timestamps a cero.
#[derive(Default)]
struct Rebase {
    base_ms: Option<u32>,
}

impl Rebase {
    fn feed(&mut self, pkt: &MediaPacket, out: &mut dyn Container) -> std::io::Result<()> {
        let ts = match pkt.kind {
            PacketKind::Video if pkt.header => 0,
            PacketKind::Video => {
                if pkt.data.len() <= video_header_len(pkt) {
                    return Ok(());
                }
                let base = match self.base_ms {
                    Some(base) => base,
                    None if pkt.keyframe => *self.base_ms.insert(pkt.ts_ms),
                    None => return Ok(()),
                };
                pkt.ts_ms.wrapping_sub(base)
            }
            PacketKind::Audio if !pkt.header && pkt.data.len() > 2 => {
                let Some(base) = self.base_ms else { return Ok(()) };
                let delta = pkt.ts_ms.wrapping_sub(base);
                if (delta as i32) < 0 {
                    return Ok(());
                }
                delta
            }
            _ => return Ok(()),
        };
        out.packet(ts, pkt)
    }
}

fn video_header_len(pkt: &MediaPacket) -> usize {
    if pkt.data.first().is_some_and(|b| b & 0x80 != 0) { 8 } else { 5 }
}

trait Container: Send {
    fn packet(&mut self, ts_ms: u32, pkt: &MediaPacket) -> std::io::Result<()>;
    fn bytes_written(&self) -> u64;
    fn finish(&mut self) -> std::io::Result<()>;
    /// ¿Toca dejar el archivo legible (ver `Mp4Writer::checkpoint`)?
    fn checkpoint_due(&self, _since_last: std::time::Duration) -> bool {
        false
    }
    fn checkpoint(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// Salida que se puede asegurar en disco (en los tests, en memoria).
trait Durable: Write {
    fn sync(&mut self) -> std::io::Result<()>;
    /// Recorta (o alarga) la salida a `len` bytes.
    fn set_len(&mut self, len: u64) -> std::io::Result<()>;
}

impl Durable for BufWriter<File> {
    fn sync(&mut self) -> std::io::Result<()> {
        self.flush()?;
        match self.get_ref().sync_data() {
            Ok(()) => Ok(()),
            // Sistemas de archivos de red o externos que no admiten fsync (EINVAL=22, ENOTSUP=45, EOPNOTSUPP=102).
            Err(e) if matches!(e.raw_os_error(), Some(22 | 45 | 102)) => Ok(()),
            Err(e) => Err(e),
        }
    }

    fn set_len(&mut self, len: u64) -> std::io::Result<()> {
        self.flush()?;
        self.get_ref().set_len(len)
    }
}

impl Durable for std::io::Cursor<Vec<u8>> {
    fn sync(&mut self) -> std::io::Result<()> {
        Ok(())
    }

    fn set_len(&mut self, len: u64) -> std::io::Result<()> {
        self.get_mut().resize(len as usize, 0);
        Ok(())
    }
}

/// Puntos de control: cada cierto tiempo se cierra el bloque de datos y se
/// escribe detrás un índice (moov) válido. Si la app se cierra de golpe (o se
/// va la luz), el archivo se abre con todo lo grabado hasta el último.
const CHECKPOINT_MIN: std::time::Duration = std::time::Duration::from_secs(30);
const CHECKPOINT_MAX: std::time::Duration = std::time::Duration::from_secs(300);
/// Cada índice intermedio se queda en el archivo (como `free`): no puede
/// ocupar más de 1/50 (2 %) de lo grabado desde el anterior.
const CHECKPOINT_RATIO: u64 = 50;
/// Un índice de hasta este tamaño (unos minutos de grabación) se repite cada
/// `CHECKPOINT_MIN` aunque se haya grabado poco (escena quieta).
const CHECKPOINT_SMALL: u64 = 256 * 1024;

// ---------- MP4 ----------

mod index;
use index::{Boxes, Runs, Table};

#[derive(Default)]
struct TrackIndex {
    sizes: Table,
    offsets: Table,
    count: u32,
    timing: Runs,
}

impl TrackIndex {
    fn sample(&mut self, offset: u64, size: u32) -> std::io::Result<()> {
        self.sizes.append(&size.to_be_bytes())?;
        self.offsets.append(&offset.to_be_bytes())?;
        self.count += 1;
        Ok(())
    }

    /// `switches`: muestra (desde 0) en la que empieza cada descripción a
    /// partir de la segunda (ver `MovieIndex::later_configs`).
    fn write<'a>(&'a self, b: &mut Boxes<'a>, switches: &[u32]) {
        sample_to_chunk(b, switches);
        full_box(b, b"stsz", 0, 0, |b| {
            put32(b, 0);
            put32(b, self.count);
            b.table(&self.sizes);
        });
        full_box(b, b"co64", 0, 0, |b| {
            put32(b, self.count);
            b.table(&self.offsets);
        });
    }
}

struct Mp4Writer<W: Write + Seek> {
    w: W,
    pos: u64,
    mdat_start: u64,
    mdat_open: bool,
    index: MovieIndex,
    /// Posición y tamaño del último índice intermedio.
    checkpoint: Option<(u64, u64)>,
    /// Falló la escritura de las tablas (su archivo temporal está en el disco
    /// del sistema, no en el de la grabación): pueden haber quedado a medias y
    /// un índice construido con ellas no se podría abrir. Vale el último intermedio.
    index_broken: bool,
}

struct MovieIndex {
    width: u32,
    height: u32,
    fps: u32,
    audio_bitrate: u32,
    hevc: bool,
    video_config: Vec<u8>,
    /// Configuraciones del códec que llegaron con la grabación en marcha (al
    /// recrearse la sesión de VideoToolbox puede cambiar su SPS/PPS) y la
    /// muestra desde la que valen. Cada una es otra descripción en `stsd`: sin
    /// ellas, lo grabado después se decodificaría con la anterior.
    later_configs: Vec<(u32, Vec<u8>)>,
    video: TrackIndex,
    /// Nombres de las pistas de audio: 0 = mezcla final; 1.. = pistas separadas
    /// en el orden que fijó `start_stems` (solo se escriben las que reciben muestras).
    audio_names: Vec<String>,
    audios: Vec<AudioTrackIndex>,
    video_previous: Option<u32>,
    video_duration: u64,
    cts: Runs,
    has_cts: bool,
    keyframes: Table,
    keyframe_count: u32,
}

const VIDEO_TIMESCALE: u32 = 1000;
const AUDIO_TIMESCALE: u32 = 48_000;
const MOVIE_TIMESCALE: u32 = 1000;

#[derive(Default)]
struct AudioTrackIndex {
    index: TrackIndex,
    first: Option<u64>,
    last: u64,
}

/// Pista de audio a la que pertenece un paquete: 0 para la mezcla final y
/// 1.. para las pistas separadas (ver `flv::STEM_TRACK_BASE`).
fn audio_track_of(pkt: &MediaPacket) -> usize {
    if pkt.track >= STEM_TRACK_BASE {
        usize::from(pkt.track - STEM_TRACK_BASE) + 1
    } else {
        0
    }
}

impl<W: Write + Seek> Mp4Writer<W> {
    /// Grabador con una sola pista de audio («Final Mix»): sólo para pruebas.
    #[cfg(test)]
    fn new(w: W, info: &StreamInfo) -> std::io::Result<Self> {
        Self::with_audio_tracks(w, info, vec!["Final Mix".to_string()])
    }

    /// Grabador con las pistas de audio indicadas (la primera es la mezcla
    /// final y las demás, las pistas separadas en el orden de `start_stems`).
    fn with_audio_tracks(mut w: W, info: &StreamInfo, audio_names: Vec<String>) -> std::io::Result<Self> {
        let audio_names = if audio_names.is_empty() { vec!["Final Mix".to_string()] } else { audio_names };
        let mut head = Boxes::default();
        mp4_box(&mut head, b"ftyp", |b| {
            b.bytes.extend_from_slice(b"isom");
            b.bytes.extend_from_slice(&0x200u32.to_be_bytes());
            b.bytes.extend_from_slice(b"isomiso2mp41");
        });
        let mdat_start = head.len();
        head.bytes.extend_from_slice(&OPEN_MDAT);
        head.write_to(&mut w)?;
        let audios = (0..audio_names.len()).map(|_| AudioTrackIndex::default()).collect();
        Ok(Self {
            w,
            checkpoint: None,
            index_broken: false,
            pos: head.len(),
            mdat_start,
            mdat_open: true,
            index: MovieIndex {
                width: info.width,
                height: info.height,
                fps: info.fps.max(1),
                audio_bitrate: info.audio_kbps * 1000,
                hevc: info.hevc,
                video_config: Vec::new(),
                later_configs: Vec::new(),
                video: TrackIndex::default(),
                audio_names,
                audios,
                video_previous: None,
                video_duration: 0,
                cts: Runs::default(),
                has_cts: false,
                keyframes: Table::default(),
                keyframe_count: 0,
            },
        })
    }
}

/// Cabecera de un mdat abierto: tamaño 0 («hasta el final del archivo»,
/// válido para la última caja) y 8 bytes de relleno donde irá el tamaño de
/// 64 bits al cerrarlo (ver `Mp4Writer::close_mdat`).
const OPEN_MDAT: [u8; 16] = [0, 0, 0, 0, b'm', b'd', b'a', b't', 0, 0, 0, 0, 0, 0, 0, 0];

impl<W: Write + Seek + Durable> Mp4Writer<W> {
    /// Pone su tamaño real al mdat abierto.
    fn close_mdat(&mut self) -> std::io::Result<()> {
        if !self.mdat_open {
            return Ok(());
        }
        let size = self.pos - self.mdat_start;
        let mut header = [0u8; 16];
        header[..4].copy_from_slice(&1u32.to_be_bytes());
        header[4..8].copy_from_slice(b"mdat");
        header[8..].copy_from_slice(&size.to_be_bytes());
        self.w.seek(SeekFrom::Start(self.mdat_start))?;
        self.w.write_all(&header)?;
        self.w.seek(SeekFrom::Start(self.pos))?;
        self.mdat_open = false;
        Ok(())
    }

    fn ensure_mdat_open(&mut self) -> std::io::Result<()> {
        if self.mdat_open {
            return Ok(());
        }
        let next_mdat = self.pos;
        if let Err(e) = self.w.write_all(&OPEN_MDAT) {
            let _ = self.w.set_len(next_mdat);
            let _ = self.w.seek(SeekFrom::Start(next_mdat));
            return Err(e);
        }
        self.mdat_start = next_mdat;
        self.pos = next_mdat + OPEN_MDAT.len() as u64;
        self.mdat_open = true;
        Ok(())
    }

    /// El índice intermedio anterior pasa a ser relleno (`free`): sólo vale el último.
    fn retire_checkpoint(&mut self) -> std::io::Result<()> {
        if let Some((at, _)) = self.checkpoint.take() {
            self.w.seek(SeekFrom::Start(at + 4))?;
            self.w.write_all(b"free")?;
            self.w.seek(SeekFrom::Start(self.pos))?;
        }
        Ok(())
    }

    /// Deja el archivo legible tal como está: cierra el mdat, escribe detrás
    /// un índice con todo lo grabado, lo asegura en disco, retira el anterior
    /// y abre otro mdat. En cualquier punto de un cierre brusco queda al menos
    /// un índice válido (el nuevo o, si no llegó a disco, el anterior).
    fn write_checkpoint(&mut self) -> std::io::Result<()> {
        if self.index.video_config.is_empty() || self.index.video.count == 0 {
            return Ok(());
        }
        self.close_mdat()?;
        let at = self.pos;
        let moov = self.index.build_moov_at(true);
        let len = moov.len();
        if let Err(e) = moov.write_to(&mut self.w).and_then(|()| self.w.sync()) {
            let _ = self.w.set_len(at);
            let _ = self.w.seek(SeekFrom::Start(at));
            return Err(e);
        }
        self.pos = at + len;
        self.retire_checkpoint()?;
        self.checkpoint = Some((at, len));
        self.ensure_mdat_open()
    }
}

impl MovieIndex {
    // Completa la duración de la última muestra de cada pista una sola vez.
    fn finish_timing(&mut self) -> std::io::Result<()> {
        if self.video.count != 0 {
            let last = (VIDEO_TIMESCALE / self.fps).max(1);
            self.video.timing.push(last)?;
            self.video_duration += u64::from(last);
        }
        for audio in self.audios.iter_mut() {
            if audio.index.count != 0 {
                audio.index.timing.push(1024)?;
            }
        }
        Ok(())
    }

    fn build_moov(&self) -> Boxes<'_> {
        self.build_moov_at(false)
    }

    /// `pending`: índice intermedio, sin `finish_timing` (se cuenta la duración
    /// de la última muestra de cada pista sin añadirla).
    fn build_moov_at(&self, pending: bool) -> Boxes<'_> {
        let video_extra = (pending && self.video.count != 0).then(|| (VIDEO_TIMESCALE / self.fps.max(1)).max(1));
        let video_duration = self.video_duration + u64::from(video_extra.unwrap_or(0));
        // (índice, inicio en ms, duración en ms) por pista de audio con muestras.
        let audios: Vec<(usize, u32, u32)> = self
            .audios
            .iter()
            .enumerate()
            .filter(|(_, track)| track.first.is_some())
            .map(|(ix, track)| {
                let first = track.first.unwrap_or(0);
                let duration = track.last + 1024 - first;
                let duration_ms = (duration * 1000).div_ceil(u64::from(AUDIO_TIMESCALE)) as u32;
                let start = (first * 1000 / u64::from(AUDIO_TIMESCALE)) as u32;
                (ix, start, duration_ms)
            })
            .collect();
        let audio_end = audios
            .iter()
            .map(|&(_, start, duration)| u64::from(start) + u64::from(duration))
            .max()
            .unwrap_or(0);
        let movie_duration = video_duration.max(audio_end);
        let mut moov = Boxes::default();
        mp4_box(&mut moov, b"moov", |b| {
            full_box(b, b"mvhd", 0, 0, |b| {
                put32(b, 0);
                put32(b, 0);
                put32(b, MOVIE_TIMESCALE);
                put32(b, movie_duration as u32);
                put32(b, 0x0001_0000);
                put16(b, 0x0100);
                b.bytes.extend_from_slice(&[0; 10]);
                put_matrix(b);
                b.bytes.extend_from_slice(&[0; 24]);
                put32(b, 3);
            });
            // --- pista de vídeo ---
            mp4_box(b, b"trak", |b| {
                tkhd(b, 1, video_duration as u32, false, self.width, self.height);
                mp4_box(b, b"mdia", |b| {
                    mdhd(b, VIDEO_TIMESCALE, video_duration);
                    hdlr(b, b"vide", "VideoHandler");
                    mp4_box(b, b"minf", |b| {
                        full_box(b, b"vmhd", 0, 1, |b| b.bytes.extend_from_slice(&[0; 8]));
                        dinf(b);
                        mp4_box(b, b"stbl", |b| {
                            full_box(b, b"stsd", 0, 0, |b| {
                                let configs = std::iter::once(&self.video_config).chain(self.later_configs.iter().map(|(_, c)| c));
                                put32(b, 1 + self.later_configs.len() as u32);
                                let (entry, config_box) =
                                    if self.hevc { (b"hvc1", b"hvcC") } else { (b"avc1", b"avcC") };
                                for config in configs {
                                mp4_box(b, entry, |b| {
                                    b.bytes.extend_from_slice(&[0; 6]);
                                    put16(b, 1);
                                    b.bytes.extend_from_slice(&[0; 16]);
                                    put16(b, self.width as u16);
                                    put16(b, self.height as u16);
                                    put32(b, 0x0048_0000);
                                    put32(b, 0x0048_0000);
                                    put32(b, 0);
                                    put16(b, 1);
                                    b.bytes.extend_from_slice(&[0; 32]);
                                    put16(b, 0x0018);
                                    put16(b, 0xFFFF);
                                    mp4_box(b, config_box, |b| b.bytes.extend_from_slice(config));
                                    mp4_box(b, b"colr", |b| {
                                        b.bytes.extend_from_slice(b"nclx");
                                        put16(b, 1); // BT.709 primaries
                                        put16(b, 13); // sRGB transfer (IEC 61966-2-1)
                                        put16(b, 1); // BT.709 matrix
                                        b.bytes.push(0); // video range
                                    });
                                });
                                }
                            });
                            full_box(b, b"stts", 0, 0, |b| self.video.timing.write_with(b, video_extra));
                            if self.has_cts {
                                full_box(b, b"ctts", 1, 0, |b| self.cts.write(b));
                            }
                            full_box(b, b"stss", 0, 0, |b| {
                                put32(b, self.keyframe_count);
                                b.table(&self.keyframes);
                            });
                            let switches: Vec<u32> = self.later_configs.iter().map(|(at, _)| *at).collect();
                            self.video.write(b, &switches);
                        });
                    });
                });
            });
            // --- pistas de audio: mezcla final y, con grabación multipista,
            //     micrófono / sistema / aplicación por separado ---
            for &(ix, audio_start, audio_duration_ms) in &audios {
                let track = &self.audios[ix];
                let audio_extra = (pending && track.index.count != 0).then_some(1024);
                let audio_end = audio_start + audio_duration_ms;
                let audio_duration = track.last + 1024 - track.first.unwrap_or(0);
                mp4_box(b, b"trak", |b| {
                    tkhd(b, 2 + ix as u32, audio_end, true, 0, 0);
                    if audio_start != 0 {
                        // El primer AAC puede empezar después del primer fotograma.
                        mp4_box(b, b"edts", |b| full_box(b, b"elst", 0, 0, |b| {
                            put32(b, 2);
                            for (duration, media_time) in [(audio_start, u32::MAX), (audio_duration_ms as u32, 0)] {
                                put32(b, duration);
                                put32(b, media_time);
                                put32(b, 0x0001_0000);
                            }
                        }));
                    }
                    mp4_box(b, b"mdia", |b| {
                        mdhd(b, AUDIO_TIMESCALE, audio_duration);
                        hdlr(b, b"soun", &self.audio_names[ix]);
                        mp4_box(b, b"minf", |b| {
                            full_box(b, b"smhd", 0, 0, |b| put32(b, 0));
                            dinf(b);
                            mp4_box(b, b"stbl", |b| {
                                full_box(b, b"stsd", 0, 0, |b| {
                                    put32(b, 1);
                                    mp4_box(b, b"mp4a", |b| {
                                        b.bytes.extend_from_slice(&[0; 6]);
                                        put16(b, 1);
                                        b.bytes.extend_from_slice(&[0; 8]);
                                        put16(b, 2);
                                        put16(b, 16);
                                        put32(b, 0);
                                        put32(b, AUDIO_TIMESCALE << 16);
                                        full_box(b, b"esds", 0, 0, |b| {
                                            // ES_Descriptor
                                            b.bytes.extend_from_slice(&[0x03, 25, 0x00, 0x02, 0x00]);
                                            // DecoderConfigDescriptor: AAC, AudioStream
                                            b.bytes.extend_from_slice(&[0x04, 17, 0x40, 0x15, 0, 0, 0]);
                                            put32(b, self.audio_bitrate);
                                            put32(b, self.audio_bitrate);
                                            b.bytes.extend_from_slice(&[0x05, 2]);
                                            b.bytes.extend_from_slice(&AAC_LC_48K_STEREO_ASC);
                                            // SLConfigDescriptor
                                            b.bytes.extend_from_slice(&[0x06, 1, 0x02]);
                                        });
                                    });
                                });
                                full_box(b, b"stts", 0, 0, |b| {
                                    track.index.timing.write_with(b, audio_extra);
                                });
                                track.index.write(b, &[]);
                            });
                        });
                    });
                });
            }
        });
        moov
    }
}

impl<W: Write + Seek + Send + Durable> Container for Mp4Writer<W> {
    fn packet(&mut self, ts_ms: u32, pkt: &MediaPacket) -> std::io::Result<()> {
        let at = match pkt.kind {
            PacketKind::Video if pkt.header => {
                self.index.video_header(pkt);
                return Ok(());
            }
            PacketKind::Audio if pkt.header => return Ok(()),
            PacketKind::Video => video_header_len(pkt),
            PacketKind::Audio => 2,
            PacketKind::Script => return Ok(()),
        };
        let Some(data) = pkt.data.get(at..) else {
            return Ok(());
        };
        let size = u32::try_from(data.len()).map_err(|_| {
            std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                tr("Muestra demasiado grande para la tabla stsz", "Sample too large for the stsz table"),
            )
        })?;
        self.ensure_mdat_open()?;
        let offset = self.pos;
        self.w.write_all(data)?;
        self.pos += u64::from(size);
        if let Err(e) = self.index.add(ts_ms, pkt, at, offset, size) {
            self.index_broken = true;
            return Err(e);
        }
        Ok(())
    }

    fn bytes_written(&self) -> u64 {
        self.pos
    }

    fn finish(&mut self) -> std::io::Result<()> {
        self.close_mdat()?;
        // Un fallo a mitad de escribir datos puede dejar bytes detrás de `pos`:
        // el archivo sigue donde termina lo que sí está en el índice.
        self.w.set_len(self.pos)?;
        if self.index_broken || self.checkpoint.is_some_and(|(at, len)| at + len == self.pos) {
            // Sin índice final fiable (o si el último intermedio ya cierra el archivo
            // tras fallar la apertura del siguiente mdat) se conserva el último intermedio.
            return self.w.sync();
        }
        let written = self.index.finish_timing().and_then(|()| self.index.build_moov().write_to(&mut self.w));
        if let Err(e) = written {
            // Un índice a medias tras el intermedio lo taparía: fuera.
            let _ = self.w.set_len(self.pos);
            let _ = self.w.sync();
            return Err(e);
        }
        self.w.sync()?;
        self.retire_checkpoint()?;
        self.w.flush()
    }

    fn checkpoint_due(&self, since_last: std::time::Duration) -> bool {
        if !self.mdat_open {
            return false;
        }
        let written = self.pos.saturating_sub(self.mdat_start);
        if written == 0 {
            return false;
        }
        let last = self.checkpoint.map_or(0, |(_, len)| len);
        let worth_it = last <= CHECKPOINT_SMALL || written >= last.saturating_mul(CHECKPOINT_RATIO);
        since_last >= CHECKPOINT_MAX || (since_last >= CHECKPOINT_MIN && worth_it)
    }

    fn checkpoint(&mut self) -> std::io::Result<()> {
        if self.index_broken {
            return Ok(());
        }
        self.write_checkpoint()
    }
}

/// Descripciones de vídeo como mucho (una por recreación de la sesión).
const MAX_VIDEO_CONFIGS: usize = 64;

impl MovieIndex {
    /// Cabecera del códec: la primera, o una distinta con la grabación en marcha.
    fn video_header(&mut self, pkt: &MediaPacket) {
        let config = pkt.data.get(5..).unwrap_or_default();
        let hevc = video_header_len(pkt) == 8;
        if self.video_config.is_empty() {
            self.video_config.extend_from_slice(config);
            self.hevc = hevc;
            return;
        }
        let current = self.later_configs.last().map_or(&self.video_config, |(_, c)| c);
        if config.is_empty() || hevc != self.hevc || current.as_slice() == config {
            return;
        }
        let at = self.video.count;
        if at == 0 {
            // Aún no hay muestras: vale la nueva desde el principio.
            self.video_config = config.to_vec();
        } else if self.later_configs.last().is_some_and(|(from, _)| *from == at) {
            self.later_configs.last_mut().unwrap().1 = config.to_vec();
        } else if self.later_configs.len() + 1 < MAX_VIDEO_CONFIGS {
            log::info!("Grabación: cambia la configuración del vídeo en la muestra {at}");
            self.later_configs.push((at, config.to_vec()));
        }
    }

    /// Añade a las tablas la muestra de `size` bytes que empieza en `offset`.
    fn add(&mut self, ts_ms: u32, pkt: &MediaPacket, at: usize, offset: u64, size: u32) -> std::io::Result<()> {
        let index = self;
        if pkt.kind == PacketKind::Video {
            let cts_ms = if at >= 3 {
                let b0 = pkt.data[at - 3];
                let sign = if b0 & 0x80 != 0 { 0xFF } else { 0x00 };
                i32::from_be_bytes([sign, b0, pkt.data[at - 2], pkt.data[at - 1]]) as u32
            } else {
                0
            };
            index.has_cts |= cts_ms != 0;
            index.cts.push(cts_ms)?;
            if let Some(previous) = index.video_previous.replace(ts_ms) {
                let duration = ts_ms.saturating_sub(previous).max(1);
                index.video.timing.push(duration)?;
                index.video_duration += u64::from(duration);
            }
            index.video.sample(offset, size)?;
            if pkt.keyframe {
                index.keyframes.append(&index.video.count.to_be_bytes())?;
                index.keyframe_count += 1;
            }
        } else {
            let wire_dts = u64::from(ts_ms) * u64::from(AUDIO_TIMESCALE) / 1000;
            let Some(audio) = index.audios.get_mut(audio_track_of(pkt)) else { return Ok(()) };
            if audio.first.is_some() {
                let expected = audio.last + 1024;
                // El redondeo de RTMP llega a 1 ms. Sólo un hueco real cambia
                // la duración AAC nominal de 1024 muestras.
                let next = if wire_dts > expected + u64::from(AUDIO_TIMESCALE / 1000) { wire_dts } else { expected };
                audio.index.timing.push(u32::try_from(next - audio.last)
                    .map_err(|_| std::io::Error::other(tr("Hueco de audio fuera de rango", "Audio gap out of range")))?)?;
                audio.last = next;
            } else {
                audio.first = Some(wire_dts);
                audio.last = wire_dts;
            }
            audio.index.sample(offset, size)?;
        }
        Ok(())
    }
}

fn put16(b: &mut Boxes<'_>, v: u16) {
    b.bytes.extend_from_slice(&v.to_be_bytes());
}

fn put32(b: &mut Boxes<'_>, v: u32) {
    b.bytes.extend_from_slice(&v.to_be_bytes());
}

fn put_matrix(b: &mut Boxes<'_>) {
    for v in [0x0001_0000u32, 0, 0, 0, 0x0001_0000, 0, 0, 0, 0x4000_0000] {
        put32(b, v);
    }
}

fn mp4_box<'a>(out: &mut Boxes<'a>, kind: &[u8; 4], body: impl FnOnce(&mut Boxes<'a>)) {
    let start = out.len();
    let header = out.bytes.len();
    out.bytes.extend_from_slice(&[0; 4]);
    out.bytes.extend_from_slice(kind);
    body(out);
    let size = (out.len() - start) as u32;
    out.bytes[header..header + 4].copy_from_slice(&size.to_be_bytes());
}

fn full_box<'a>(out: &mut Boxes<'a>, kind: &[u8; 4], version: u8, flags: u32, body: impl FnOnce(&mut Boxes<'a>)) {
    mp4_box(out, kind, |b| {
        put32(b, ((version as u32) << 24) | (flags & 0xFF_FFFF));
        body(b);
    });
}

fn tkhd(b: &mut Boxes<'_>, track_id: u32, duration: u32, audio: bool, width: u32, height: u32) {
    full_box(b, b"tkhd", 0, 0x7, |b| {
        put32(b, 0);
        put32(b, 0);
        put32(b, track_id);
        put32(b, 0);
        put32(b, duration);
        b.bytes.extend_from_slice(&[0; 8]);
        put16(b, 0);
        put16(b, 0);
        put16(b, if audio { 0x0100 } else { 0 });
        put16(b, 0);
        put_matrix(b);
        put32(b, width << 16);
        put32(b, height << 16);
    });
}

fn mdhd(b: &mut Boxes<'_>, timescale: u32, duration: u64) {
    // A 48 kHz la duración supera los 32 bits tras 24 h 51 min de grabación.
    let wide = duration > u64::from(u32::MAX);
    full_box(b, b"mdhd", u8::from(wide), 0, |b| {
        b.bytes.extend_from_slice(if wide { &[0; 16][..] } else { &[0; 8][..] });
        put32(b, timescale);
        if wide {
            b.bytes.extend_from_slice(&duration.to_be_bytes());
        } else {
            put32(b, duration as u32);
        }
        put16(b, 0x55C4); // 'und'
        put16(b, 0);
    });
}

fn hdlr(b: &mut Boxes<'_>, kind: &[u8; 4], name: &str) {
    full_box(b, b"hdlr", 0, 0, |b| {
        put32(b, 0);
        b.bytes.extend_from_slice(kind);
        b.bytes.extend_from_slice(&[0; 12]);
        b.bytes.extend_from_slice(name.as_bytes());
        b.bytes.push(0);
    });
}

fn dinf(b: &mut Boxes<'_>) {
    mp4_box(b, b"dinf", |b| {
        full_box(b, b"dref", 0, 0, |b| {
            put32(b, 1);
            full_box(b, b"url ", 0, 1, |_| {});
        });
    });
}

/// Una muestra por chunk (el chunk n es la muestra n). Con `switches`, la
/// descripción de muestra cambia en cada uno (la segunda, la tercera…).
fn sample_to_chunk(b: &mut Boxes<'_>, switches: &[u32]) {
    full_box(b, b"stsc", 0, 0, |b| {
        put32(b, 1 + switches.len() as u32);
        let entries = std::iter::once((0, 1)).chain(switches.iter().zip(2u32..).map(|(at, desc)| (*at, desc)));
        for (first_sample, description) in entries {
            put32(b, first_sample + 1);
            put32(b, 1);
            put32(b, description);
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine::flv;

    #[test]
    fn video_timing_preserves_short_and_long_gaps() {
        let info = StreamInfo { width: 320, height: 180, fps: 60, video_kbps: 1000, audio_kbps: 128, hevc: false };
        let mut mp4 = Mp4Writer::new(std::io::Cursor::new(Vec::new()), &info).unwrap();
        for ts in [5, 21, 38, 293, 549, 549, 500, u32::MAX] {
            mp4.packet(ts, &flv::video_frame(&[1], true, ts, 0, false)).unwrap();
        }
        mp4.index.finish_timing().unwrap();
        let mut boxes = Boxes::default();
        mp4.index.video.timing.write(&mut boxes);
        let mut data = Vec::new();
        boxes.write_to(&mut data).unwrap();
        let mut durations = Vec::new();
        for run in data[4..].as_chunks::<8>().0 {
            let count = u32::from_be_bytes(run[..4].try_into().unwrap());
            let value = u32::from_be_bytes(run[4..].try_into().unwrap());
            durations.extend(std::iter::repeat_n(value, count as usize));
        }
        assert_eq!(durations, [16, 17, 255, 256, 1, 1, u32::MAX - 500, 16]);
        assert_eq!(mp4.index.video_duration, durations.into_iter().map(u64::from).sum::<u64>());
    }

    #[test]
    fn box_sizes_are_patched() {
        let mut b = Boxes::default();
        mp4_box(&mut b, b"moov", |b| full_box(b, b"mvhd", 0, 0, |b| put32(b, 7)));
        assert_eq!(&b.bytes[..8], &[0, 0, 0, 24, b'm', b'o', b'o', b'v']);
        assert_eq!(&b.bytes[8..12], &16u32.to_be_bytes());
    }

    #[test]
    fn mp4_preserves_audio_start_and_discontinuities() {
        let info = StreamInfo { width: 320, height: 180, fps: 60, video_kbps: 1000, audio_kbps: 128, hevc: false };
        let mut mp4 = Mp4Writer::new(std::io::Cursor::new(Vec::new()), &info).unwrap();
        for ts in [15, 36, 58, 215, 236] {
            mp4.packet(ts, &flv::audio_frame(&[1], ts)).unwrap();
        }
        mp4.index.finish_timing().unwrap();
        let mut moov = Vec::new();
        mp4.index.build_moov().write_to(&mut moov).unwrap();
        let colr = moov.windows(4).position(|tag| tag == b"colr").unwrap();
        assert_eq!(&moov[colr + 4..colr + 15], &[b'n', b'c', b'l', b'x', 0, 1, 0, 13, 0, 1, 0]);
        let stts = moov.windows(4).rposition(|tag| tag == b"stts").unwrap();
        let runs: Vec<_> = moov[stts + 8..stts + 36].chunks_exact(4)
            .map(|bytes| u32::from_be_bytes(bytes.try_into().unwrap())).collect();
        assert_eq!(runs, [3, 2, 1024, 1, 7552, 2, 1024]);
        let edit = moov.windows(4).position(|tag| tag == b"elst").unwrap();
        assert_eq!(&moov[edit + 8..edit + 20], &[0, 0, 0, 2, 0, 0, 0, 15, 255, 255, 255, 255]);
    }

    #[test]
    #[ignore = "26 horas de índices a 60 fps con AAC a 48 kHz"]
    fn day_long_recording_writes_full_index_in_blocks() {
        use std::io::{Read, SeekFrom};
        let info = StreamInfo { width: 1920, height: 1080, fps: 60, video_kbps: 6000, audio_kbps: 128, hevc: false };
        let output = BufWriter::new(tempfile::tempfile().unwrap());
        let mut mp4 = Mp4Writer::new(output, &info).unwrap();
        let mut video = flv::video_frame(&[1], true, 0, 0, false);
        let audio = flv::audio_frame(&[1], 0);
        let frames = 26 * 3600 * 60;
        let mut audio_packets = 0u64;
        for frame in 0..frames {
            let ts = (u64::from(frame) * 1000 / 60) as u32;
            video.keyframe = frame % 120 == 0;
            mp4.packet(ts, &video).unwrap();
            while audio_packets * 1024 * 1000 / 48_000 <= u64::from(ts) {
                mp4.packet((audio_packets * 1024 * 1000 / 48_000) as u32, &audio).unwrap();
                audio_packets += 1;
            }
        }
        let moov_at = mp4.pos;
        mp4.finish().unwrap();
        let index = &mp4.index;
        assert_eq!(index.video.count, frames);
        assert_eq!(u64::from(index.audios[0].index.count), audio_packets);
        let moov = index.build_moov();
        assert!(moov.bytes.len() < 2048 && moov.len() > 128 * 1024 * 1024);
        assert_eq!(mp4.w.get_ref().metadata().unwrap().len(), moov_at + moov.len());
        let mdhd = moov.bytes.windows(4).rposition(|b| b == b"mdhd").unwrap();
        assert_eq!(moov.bytes[mdhd + 4], 1);
        assert_eq!(&moov.bytes[mdhd + 28..mdhd + 36], &(audio_packets * 1024).to_be_bytes());
        let last_audio_offset = mp4.mdat_start + 16 + u64::from(frames) + audio_packets - 2;
        let mut file = mp4.w.into_inner().unwrap();
        file.seek(SeekFrom::End(-8)).unwrap();
        let mut last = [0; 8];
        file.read_exact(&mut last).unwrap();
        // El audio o el vídeo puede ser la última muestra de mdat.
        assert!((last_audio_offset..=last_audio_offset + 1).contains(&u64::from_be_bytes(last)));
        println!("{frames} fotogramas, {audio_packets} paquetes AAC, {} bytes de índice", moov.len());
    }

    /// Cajas de primer nivel: (tipo, posición, tamaño).
    fn top_level_boxes(bytes: &[u8]) -> Vec<(String, u64, u64)> {
        let mut boxes = Vec::new();
        let mut at = 0u64;
        while at + 8 <= bytes.len() as u64 {
            let i = at as usize;
            let size32 = u32::from_be_bytes(bytes[i..i + 4].try_into().unwrap()) as u64;
            let kind = String::from_utf8_lossy(&bytes[i + 4..i + 8]).to_string();
            let size = match size32 {
                0 => bytes.len() as u64 - at,
                1 => u64::from_be_bytes(bytes[i + 8..i + 16].try_into().unwrap()),
                n => n,
            };
            boxes.push((kind, at, size));
            if size < 8 {
                break;
            }
            at += size;
        }
        boxes
    }

    /// Número de muestras de vídeo (stsz) del moov en `bytes[at..]`.
    fn video_samples_in_moov(bytes: &[u8], at: u64) -> u32 {
        let moov = &bytes[at as usize..];
        let stsz = moov.windows(4).position(|tag| tag == b"stsz").unwrap();
        u32::from_be_bytes(moov[stsz + 12..stsz + 16].try_into().unwrap())
    }

    #[test]
    fn checkpoints_keep_the_file_readable_if_the_app_dies() {
        use std::io::Read;
        let info = StreamInfo { width: 320, height: 180, fps: 30, video_kbps: 1000, audio_kbps: 128, hevc: false };
        let file = tempfile::tempfile().unwrap();
        let mut mp4 = Mp4Writer::new(BufWriter::new(file.try_clone().unwrap()), &info).unwrap();
        mp4.packet(0, &flv::video_sequence_header_track(&[1, 0x64, 0, 0x1f, 0xff], false, 0)).unwrap();
        let mut ts = 0;
        let mut feed = |mp4: &mut Mp4Writer<BufWriter<File>>, frames: u32| {
            for _ in 0..frames {
                mp4.packet(ts, &flv::video_frame(&[7; 300], ts % 1000 == 0, ts, 0, false)).unwrap();
                mp4.packet(ts, &flv::audio_frame(&[3; 40], ts)).unwrap();
                ts += 33;
            }
        };
        let read = |file: &File| {
            let mut bytes = Vec::new();
            let mut file = file.try_clone().unwrap();
            file.seek(SeekFrom::Start(0)).unwrap();
            file.read_to_end(&mut bytes).unwrap();
            bytes
        };
        feed(&mut mp4, 90);
        mp4.checkpoint().unwrap();
        feed(&mut mp4, 60);
        mp4.checkpoint().unwrap();
        feed(&mut mp4, 30);
        mp4.w.flush().unwrap();
        // La app muere aquí: hay un índice válido con las 150 primeras muestras.
        let bytes = read(&file);
        let boxes = top_level_boxes(&bytes);
        let kinds: Vec<_> = boxes.iter().map(|(k, ..)| k.as_str()).collect();
        assert_eq!(kinds, ["ftyp", "mdat", "free", "mdat", "moov", "mdat"]);
        assert_eq!(video_samples_in_moov(&bytes, boxes[4].1), 150);
        // Cada muestra que cita el índice está dentro de un mdat cerrado.
        let last_mdat = &boxes[3];
        assert_eq!(last_mdat.1 + last_mdat.2, boxes[4].1);
        // Al terminar bien, un solo índice al final con todo.
        mp4.finish().unwrap();
        let bytes = read(&file);
        let boxes = top_level_boxes(&bytes);
        let kinds: Vec<_> = boxes.iter().map(|(k, ..)| k.as_str()).collect();
        assert_eq!(kinds, ["ftyp", "mdat", "free", "mdat", "free", "mdat", "moov"]);
        assert_eq!(video_samples_in_moov(&bytes, boxes[6].1), 180);
        assert_eq!(boxes[6].1 + boxes[6].2, bytes.len() as u64);
    }

    /// Entradas de `stsd` y de `stsc` de la pista de vídeo (la primera `stsd`).
    fn video_descriptions(bytes: &[u8]) -> (u32, Vec<[u32; 3]>) {
        let at = |tag: &[u8]| bytes.windows(4).position(|w| w == tag).unwrap();
        let u32_at = |i: usize| u32::from_be_bytes(bytes[i..i + 4].try_into().unwrap());
        let stsd = at(b"stsd");
        let stsc = at(b"stsc");
        let entries = (0..u32_at(stsc + 8) as usize).map(|k| {
            let e = stsc + 12 + k * 12;
            [u32_at(e), u32_at(e + 4), u32_at(e + 8)]
        });
        (u32_at(stsd + 8), entries.collect())
    }

    #[test]
    fn a_new_codec_configuration_mid_recording_gets_its_own_description() {
        let info = StreamInfo { width: 320, height: 180, fps: 30, video_kbps: 1000, audio_kbps: 128, hevc: false };
        let mut mp4 = Mp4Writer::new(std::io::Cursor::new(Vec::new()), &info).unwrap();
        let header = |config: &[u8]| flv::video_sequence_header_track(config, false, 0);
        let (a, b) = ([1, 0x64, 0, 0x1f, 0xff], [1, 0x64, 0, 0x28, 0xff]);
        mp4.packet(0, &header(&a)).unwrap();
        for frame in 0..90u32 {
            mp4.packet(frame * 33, &flv::video_frame(&[7; 50], frame % 30 == 0, frame * 33, 0, false)).unwrap();
            if frame == 59 {
                mp4.packet(0, &header(&a)).unwrap(); // repetida: no cambia nada
                mp4.packet(0, &header(&b)).unwrap(); // la sesión de VideoToolbox se recreó
            }
        }
        mp4.finish().unwrap();
        let bytes = mp4.w.into_inner();
        let (descriptions, stsc) = video_descriptions(&bytes);
        assert_eq!(descriptions, 2);
        assert_eq!(stsc, [[1, 1, 1], [61, 1, 2]], "desde la muestra 61, la segunda descripción");
        assert!(bytes.windows(a.len()).any(|w| w == a) && bytes.windows(b.len()).any(|w| w == b));
    }

    /// Con VideoToolbox de verdad: dos sesiones con perfiles distintos (otro
    /// SPS) en el mismo MP4. `MIDULIVE_MP4_OUT` guarda el archivo para
    /// decodificarlo (p. ej. `ffmpeg -v error -i ARCHIVO -f null -`).
    #[test]
    #[ignore = "VideoToolbox; deja el MP4 en MIDULIVE_MP4_OUT"]
    fn codec_change_mid_recording_with_real_encoders() {
        use crate::config::{EncoderKind, H264Profile, RateControl};
        use crate::engine::sys::{BufferPool, ColorMatrix};
        use crate::engine::video_encoder::{VideoEncoder, VideoEncoderConfig};
        use crate::engine::sys::PIXEL_FORMAT_NV12_VIDEO_RANGE;
        let pool = BufferPool::new(320, 180, PIXEL_FORMAT_NV12_VIDEO_RANGE, ColorMatrix::Bt709).unwrap();
        let frame = pool.next().unwrap();
        let mut packets = Vec::new();
        for (profile, from) in [(H264Profile::Main, 0u64), (H264Profile::High, 30)] {
            let cfg = VideoEncoderConfig {
                width: 320, height: 180, fps: 30, bitrate_kbps: 800, keyframe_sec: 1,
                kind: EncoderKind::H264Hardware, profile, rate_control: RateControl::Abr, real_time: true,
                #[cfg(target_os = "macos")]
                quality: None,
            };
            let (tx, rx) = std::sync::mpsc::channel();
            let encoder = VideoEncoder::new(&cfg, Box::new(move |pkt| tx.send(pkt).unwrap())).unwrap();
            for i in from..from + 30 {
                assert!(encoder.encode(&frame, i * 33, 33));
            }
            drop(encoder);
            packets.extend(rx);
        }
        let info = StreamInfo { width: 320, height: 180, fps: 30, video_kbps: 800, audio_kbps: 128, hevc: false };
        let mut mp4 = Mp4Writer::new(std::io::Cursor::new(Vec::new()), &info).unwrap();
        let mut rebase = Rebase::default();
        for pkt in &packets {
            rebase.feed(pkt, &mut mp4).unwrap();
        }
        mp4.finish().unwrap();
        let bytes = mp4.w.into_inner();
        let (descriptions, stsc) = video_descriptions(&bytes);
        assert_eq!(descriptions, 2, "Main y High tienen SPS distintos");
        assert_eq!(stsc.len(), 2);
        if let Some(path) = std::env::var_os("MIDULIVE_MP4_OUT") {
            std::fs::write(path, &bytes).unwrap();
        }
    }

    #[test]
    fn after_a_full_queue_video_waits_for_the_next_keyframe() {
        let (tx, rx) = bounded(1);
        let recorder = Recorder {
            tx, path: PathBuf::new(), bytes: Arc::default(), error: Arc::default(),
            dropped: AtomicU64::new(0), delivery: Arc::default(), stems: 0,
        };
        let frame = |key: bool, ts: u32| flv::video_frame(&[1; 10], key, ts, 0, false);
        let header = flv::video_sequence_header_track(&[1, 0x64, 0, 0x1f, 0xff], false, 0);
        recorder.push(&frame(true, 0));
        recorder.push(&header); // cola llena: la cabecera queda pendiente, nunca se pierde
        recorder.push(&frame(false, 33)); // cola llena: se pierde
        assert!(rx.try_recv().unwrap().keyframe);
        recorder.push(&frame(false, 66)); // depende del perdido
        recorder.push(&flv::audio_frame(&[3; 8], 70)); // sale antes la cabecera pendiente y luego el audio
        assert!(rx.try_recv().unwrap().header);
        recorder.push(&flv::audio_frame(&[3; 8], 70));
        assert_eq!(rx.try_recv().unwrap().kind, PacketKind::Audio);
        recorder.push(&frame(true, 99));
        assert_eq!(rx.try_recv().unwrap().ts_ms, 99);
        recorder.push(&frame(false, 132));
        assert_eq!(rx.try_recv().unwrap().ts_ms, 132);
        assert_eq!(recorder.dropped.load(Ordering::Relaxed), 3);
    }

    #[test]
    fn negative_cts_is_sign_extended_in_ctts() {
        let info = StreamInfo { width: 320, height: 180, fps: 60, video_kbps: 1000, audio_kbps: 128, hevc: false };
        let mut mp4 = Mp4Writer::new(std::io::Cursor::new(Vec::new()), &info).unwrap();
        mp4.packet(0, &flv::video_frame(&[1], true, 0, -16, false)).unwrap();
        mp4.index.finish_timing().unwrap();
        let mut boxes = Boxes::default();
        mp4.index.cts.write(&mut boxes);
        let mut data = Vec::new();
        boxes.write_to(&mut data).unwrap();
        let offset = i32::from_be_bytes(data[8..12].try_into().unwrap());
        assert_eq!(offset, -16);
    }

    #[test]
    fn a_broken_index_keeps_the_last_checkpoint() {
        use std::io::Read;
        let info = StreamInfo { width: 320, height: 180, fps: 30, video_kbps: 1000, audio_kbps: 128, hevc: false };
        let file = tempfile::tempfile().unwrap();
        let mut mp4 = Mp4Writer::new(BufWriter::new(file.try_clone().unwrap()), &info).unwrap();
        mp4.packet(0, &flv::video_sequence_header_track(&[1, 0x64, 0, 0x1f, 0xff], false, 0)).unwrap();
        for frame in 0..120u32 {
            let ts = frame * 33;
            mp4.packet(ts, &flv::video_frame(&[7; 300], frame % 30 == 0, ts, 0, false)).unwrap();
            if frame == 89 {
                mp4.checkpoint().unwrap();
            }
        }
        // Fallan las tablas (disco del sistema lleno) tras una escritura de datos a medias.
        mp4.index_broken = true;
        mp4.w.write_all(&[0xAB; 500]).unwrap();
        mp4.checkpoint().unwrap();
        mp4.finish().unwrap();
        let mut bytes = Vec::new();
        let mut file = file.try_clone().unwrap();
        file.seek(SeekFrom::Start(0)).unwrap();
        file.read_to_end(&mut bytes).unwrap();
        let boxes = top_level_boxes(&bytes);
        let kinds: Vec<_> = boxes.iter().map(|(k, ..)| k.as_str()).collect();
        assert_eq!(kinds, ["ftyp", "mdat", "moov", "mdat"], "el intermedio sigue siendo el índice");
        assert_eq!(video_samples_in_moov(&bytes, boxes[2].1), 90);
        let last = &boxes[3];
        assert_eq!(last.1 + last.2, bytes.len() as u64, "sin bytes sueltos al final");
        assert_eq!(bytes.len() as u64, mp4.pos);
    }

    #[test]
    fn checkpoint_index_stays_small_relative_to_the_recording() {
        let info = StreamInfo { width: 320, height: 180, fps: 30, video_kbps: 1000, audio_kbps: 128, hevc: false };
        let mut mp4 = Mp4Writer::new(std::io::Cursor::new(Vec::new()), &info).unwrap();
        mp4.checkpoint = Some((0, 1_000_000));
        mp4.pos = mp4.mdat_start + 10_000_000;
        assert!(!mp4.checkpoint_due(CHECKPOINT_MIN), "1 MB de índice para 10 MB de datos: espera");
        assert!(mp4.checkpoint_due(CHECKPOINT_MAX), "pero nunca más de 5 minutos");
        mp4.pos = mp4.mdat_start + 50_000_000;
        assert!(mp4.checkpoint_due(CHECKPOINT_MIN));
        // Con un índice pequeño, cada 30 s aunque apenas se haya grabado.
        mp4.checkpoint = Some((0, 40_000));
        mp4.pos = mp4.mdat_start + 100_000;
        assert!(mp4.checkpoint_due(CHECKPOINT_MIN));
    }

    #[test]
    fn separate_audio_tracks_keep_their_names_order_and_samples() {
        let info = StreamInfo { width: 320, height: 180, fps: 30, video_kbps: 1000, audio_kbps: 128, hevc: false };
        let names: Vec<String> = ["Final Mix", "Microphone", "Zen — YouTube", "Spotify"]
            .into_iter()
            .map(str::to_string)
            .collect();
        let mut mp4 = Mp4Writer::with_audio_tracks(std::io::Cursor::new(Vec::new()), &info, names).unwrap();
        let frame = |track: u8, ts: u32, data: &[u8]| {
            let mut pkt = flv::audio_frame(data, ts);
            pkt.track = track;
            pkt
        };
        mp4.packet(0, &frame(0, 0, &[1, 2])).unwrap();
        mp4.packet(21, &frame(STEM_TRACK_BASE, 21, &[3, 4])).unwrap();
        mp4.packet(43, &frame(STEM_TRACK_BASE + 1, 43, &[5, 6])).unwrap();
        // Un paquete de una pista que no existe se ignora sin romper el índice.
        mp4.packet(64, &frame(STEM_TRACK_BASE + 9, 64, &[7, 8])).unwrap();
        mp4.index.finish_timing().unwrap();
        let mut moov = Vec::new();
        mp4.index.build_moov().write_to(&mut moov).unwrap();
        let text = String::from_utf8_lossy(&moov);
        for name in ["Final Mix", "Microphone", "Zen — YouTube"] {
            assert!(text.contains(name), "falta el nombre de pista {name}");
        }
        assert!(!text.contains("Spotify"), "las pistas sin muestras no se escriben");
        let counts: Vec<u64> = mp4.index.audios.iter().map(|t| u64::from(t.index.count)).collect();
        assert_eq!(counts, [1, 1, 1, 0]);
    }

    #[test]
    fn interleaved_offsets_cross_four_gib() {
        let info = StreamInfo { width: 320, height: 180, fps: 60, video_kbps: 1000, audio_kbps: 128, hevc: false };
        let mut mp4 = Mp4Writer::new(std::io::Cursor::new(Vec::new()), &info).unwrap();
        let first = mp4.pos;
        for (kind, size) in [(PacketKind::Audio, 128u32), (PacketKind::Video, u32::MAX), (PacketKind::Audio, 80), (PacketKind::Video, 4)] {
            let track = if kind == PacketKind::Video { &mut mp4.index.video } else { &mut mp4.index.audios[0].index };
            track.sample(mp4.pos, size).unwrap();
            mp4.pos += u64::from(size);
        }
        for (track, expected) in [
            (PacketKind::Audio, [first, first + 128 + u64::from(u32::MAX)]),
            (PacketKind::Video, [first + 128, first + 208 + u64::from(u32::MAX)]),
        ] {
            let mut table = Vec::new();
            let mut boxes = Boxes::default();
            if track == PacketKind::Video { &mp4.index.video } else { &mp4.index.audios[0].index }.write(&mut boxes, &[]);
            boxes.write_to(&mut table).unwrap();
            let at = table.windows(4).position(|tag| tag == b"co64").unwrap() + 12;
            assert_eq!(&table[at..], expected.map(u64::to_be_bytes).as_flattened());
        }
    }

    #[test]
    fn rebase_waits_for_keyframe() {
        struct Log(Vec<(char, u32)>);
        impl Container for Log {
            fn packet(&mut self, ts: u32, pkt: &MediaPacket) -> std::io::Result<()> {
                self.0.push((if pkt.kind == PacketKind::Audio { 'a' } else { 'v' }, ts));
                Ok(())
            }
            fn bytes_written(&self) -> u64 {
                0
            }
            fn finish(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }
        let mut log = Log(Vec::new());
        let mut rebase = Rebase::default();
        let nal = [0, 0, 0, 1, 0x65];
        rebase.feed(&flv::audio_frame(&[1, 2, 3], 5000), &mut log).unwrap();
        rebase.feed(&flv::video_frame(&nal, false, 5010, 0, false), &mut log).unwrap();
        rebase.feed(&flv::video_frame(&nal, true, 5040, 0, false), &mut log).unwrap();
        rebase.feed(&flv::audio_frame(&[1, 2, 3], 5030), &mut log).unwrap();
        rebase.feed(&flv::audio_frame(&[1, 2, 3], 5051), &mut log).unwrap();
        rebase.feed(&flv::video_frame(&nal, false, 5073, 0, false), &mut log).unwrap();
        assert_eq!(log.0, vec![('v', 0), ('a', 11), ('v', 33)]);
    }
}
