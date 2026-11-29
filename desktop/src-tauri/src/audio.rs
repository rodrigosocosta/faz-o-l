//! Áudio do sistema (WASAPI loopback por processo), em duas trilhas:
//!
//! - **live**: o som do PC que quem assiste escuta. Sem o Faz o L (pra não voltar o som
//!   de outra live aberta no app) e sem o Discord (quem assiste já está na call e ouviria
//!   as vozes duas vezes). Com "só o som do jogo", só o processo da janela escolhida.
//! - **vozes**: só o Discord. Ninguém escuta essa trilha ao vivo; o gravador junta ela
//!   com a da live na hora de clipar, pra as vozes ficarem no clipe.
//!
//! O Windows só deixa *excluir* um processo por captura. Então é ao contrário: a cada
//! 2 s lista os programas que têm som (sessões de áudio), abre uma captura "incluir"
//! pra cada um que passa no filtro e mistura tudo em quadros de 10 ms, no ritmo do relógio.

use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use livekit::webrtc::audio_frame::AudioFrame;
use livekit::webrtc::audio_source::native::NativeAudioSource;
use wasapi::{AudioCaptureClient, AudioClient, Direction, Handle, SampleType, StreamMode, WaveFormat};

pub const SAMPLE_RATE: u32 = 48_000;
pub const CHANNELS: u32 = 2;
const SAMPLES_PER_CHANNEL: usize = (SAMPLE_RATE / 100) as usize; // 10 ms
const SAMPLES_PER_FRAME: usize = SAMPLES_PER_CHANNEL * CHANNELS as usize;
const BYTES_PER_FRAME: usize = SAMPLES_PER_FRAME * 4; // f32
/// Folga antes de usar uma captura (absorve pacotes que chegam fora do ritmo)
const PRIME_BYTES: usize = BYTES_PER_FRAME * 2;
/// Mais que isso na fila é atraso acumulado: joga fora o mais velho
const MAX_QUEUE_BYTES: usize = BYTES_PER_FRAME * 20;
const REFRESH_EVERY: Duration = Duration::from_secs(2);
const RETRY_AFTER: Duration = Duration::from_secs(10);

const DISCORD_EXES: [&str; 4] = ["discord.exe", "discordptb.exe", "discordcanary.exe", "discorddevelopment.exe"];

// ---------------------------------------------------------------------------
// Mixer de quem transmite (igual ao OBS): volume geral da live e volume/mudo por
// programa. Vale na hora, inclusive com a live no ar. A trilha das vozes (clipes)
// não passa por aqui.
// ---------------------------------------------------------------------------

/// Volume geral máximo (300%): o som do PC costuma chegar baixo na live.
pub const MAX_GAIN: f32 = 3.0;

pub struct AudioControl {
    /// Volume geral (bits de um f32; 1.0 = 100%)
    master: AtomicU32,
    /// Volume por executável ("chrome.exe" -> 0.0 a 3.0; 0 = mudo)
    apps: Mutex<HashMap<String, f32>>,
    /// Picos medidos desde a última leitura da página (pra os medidores)
    levels: Mutex<Levels>,
}

#[derive(Default)]
struct Levels {
    master: f32,
    apps: HashMap<String, f32>,
}

pub fn control() -> &'static AudioControl {
    static CONTROL: OnceLock<AudioControl> = OnceLock::new();
    CONTROL.get_or_init(|| AudioControl {
        master: AtomicU32::new(1.0f32.to_bits()),
        apps: Mutex::new(HashMap::new()),
        levels: Mutex::new(Levels::default()),
    })
}

impl AudioControl {
    pub fn set_master(&self, gain: f32) {
        let gain = if gain.is_finite() { gain.clamp(0.0, MAX_GAIN) } else { 1.0 };
        self.master.store(gain.to_bits(), Ordering::Relaxed);
    }

    fn master(&self) -> f32 {
        f32::from_bits(self.master.load(Ordering::Relaxed))
    }

    pub fn set_app(&self, exe: &str, gain: f32) {
        let gain = if gain.is_finite() { gain.clamp(0.0, MAX_GAIN) } else { 1.0 };
        let mut apps = self.apps.lock().unwrap_or_else(|e| e.into_inner());
        let key = exe.trim().to_lowercase();
        if (gain - 1.0).abs() < f32::EPSILON {
            apps.remove(&key);
        } else {
            apps.insert(key, gain);
        }
    }

    fn app(&self, exe: &str) -> f32 {
        self.apps.lock().map(|a| a.get(exe).copied().unwrap_or(1.0)).unwrap_or(1.0)
    }

    fn record(&self, master: f32, apps: &[(String, f32)]) {
        let mut levels = self.levels.lock().unwrap_or_else(|e| e.into_inner());
        levels.master = levels.master.max(master);
        for (exe, peak) in apps {
            let e = levels.apps.entry(exe.clone()).or_default();
            *e = e.max(*peak);
        }
    }

    /// Picos desde a última chamada (0 a 1) e zera. Programas sem som somem da lista.
    pub fn take_levels(&self) -> serde_json::Value {
        let mut levels = self.levels.lock().unwrap_or_else(|e| e.into_inner());
        let mut apps: Vec<(String, f32)> = levels.apps.drain().collect();
        apps.sort_by(|a, b| a.0.cmp(&b.0));
        let master = std::mem::take(&mut levels.master);
        serde_json::json!({
            "master": master.min(1.0),
            "apps": apps.into_iter().map(|(exe, peak)| serde_json::json!({ "exe": exe, "peak": peak.min(1.0) })).collect::<Vec<_>>(),
        })
    }
}

/// Limita sem estourar: até 0,9 passa igual; acima, comprime suave até 1,0.
fn soft_clip(x: f32) -> f32 {
    let a = x.abs();
    if a <= 0.9 {
        x
    } else {
        x.signum() * (0.9 + 0.1 * ((a - 0.9) / 0.1).tanh())
    }
}

/// Aplica o volume geral e devolve o pico (pra o medidor).
fn apply_master(mix: &mut [f32]) -> f32 {
    let gain = control().master();
    let mut peak = 0f32;
    for s in mix.iter_mut() {
        *s = soft_clip(*s * gain);
        peak = peak.max(s.abs());
    }
    peak
}

/// Nome do executável de um processo (minúsculo), pra o mixer.
fn exe_of(pid: u32) -> String {
    processes().get(&pid).map(|p| p.exe.clone()).unwrap_or_else(|| format!("pid {pid}"))
}

/// Que programas entram na trilha.
#[derive(Clone, Copy, Debug)]
pub enum Pick {
    /// Tudo menos o Faz o L e o Discord
    AllButDiscord,
    /// Tudo menos o Faz o L (com o Discord junto; o jeito antigo)
    All,
    /// Só o Discord (as vozes da call)
    Discord,
    /// Só o processo do jogo (e filhos)
    Game(u32),
}

pub fn spawn(source: NativeAudioSource, stop: Arc<AtomicBool>, pick: Pick) -> JoinHandle<()> {
    std::thread::Builder::new()
        .name(format!("fazol-audio-{pick:?}"))
        .spawn(move || {
            let _ = wasapi::initialize_mta().ok();
            let result = match pick {
                Pick::All => run_single(&source, &stop, std::process::id(), false),
                Pick::Game(pid) => run_single(&source, &stop, pid, true),
                _ => run_mixer(&source, &stop, pick),
            };
            if let Err(err) = result {
                log::error!("captura de áudio ({pick:?}) falhou: {err}");
            }
        })
        .expect("não consegui criar a thread de áudio")
}

fn format() -> WaveFormat {
    WaveFormat::new(32, 32, SampleType::Float, SAMPLE_RATE as usize, CHANNELS as usize, None)
}

fn send(source: &NativeAudioSource, samples: Vec<i16>) {
    let frame = AudioFrame {
        data: samples.into(),
        sample_rate: SAMPLE_RATE,
        num_channels: CHANNELS,
        samples_per_channel: SAMPLES_PER_CHANNEL as u32,
    };
    let _ = tauri::async_runtime::block_on(source.capture_frame(&frame));
}

fn to_i16(s: f32) -> i16 {
    (s.clamp(-1.0, 1.0) * i16::MAX as f32) as i16
}

/// Uma captura só (incluir o jogo, ou excluir o próprio app), repassando o que chega.
fn run_single(source: &NativeAudioSource, stop: &AtomicBool, pid: u32, include_tree: bool) -> Result<(), Box<dyn std::error::Error>> {
    // "Incluir" = só o jogo (tem nome no mixer); "excluir o app" = o PC todo
    let label = if include_tree { exe_of(pid) } else { "pc".to_string() };
    let mut client = AudioClient::new_application_loopback_client(pid, include_tree)?;
    let mode = StreamMode::EventsShared { autoconvert: true, buffer_duration_hns: 200_000 };
    client.initialize_client(&format(), Direction::Capture, mode, None)?;
    let event = client.set_get_eventhandle()?;
    let capture = client.get_audiocaptureclient()?;
    client.start_stream()?;

    let mut queue: VecDeque<u8> = VecDeque::with_capacity(BYTES_PER_FRAME * 20);
    while !stop.load(Ordering::Relaxed) {
        if event.wait_for_event(100).is_err() {
            continue; // sem som tocando: nada chega, só checa o stop de novo
        }
        capture.read_from_device_to_deque(&mut queue)?;
        while queue.len() >= BYTES_PER_FRAME {
            let bytes: Vec<u8> = queue.drain(..BYTES_PER_FRAME).collect();
            let gain = control().app(&label);
            let mut app_peak = 0f32;
            let mut mix: Vec<f32> = bytes
                .chunks_exact(4)
                .map(|b| {
                    let s = f32::from_le_bytes([b[0], b[1], b[2], b[3]]);
                    app_peak = app_peak.max(s.abs());
                    s * gain
                })
                .collect();
            let peak = apply_master(&mut mix);
            control().record(peak, &[(label.clone(), app_peak)]);
            send(source, mix.into_iter().map(to_i16).collect());
        }
    }
    client.stop_stream().ok();
    Ok(())
}

// ---------------------------------------------------------------------------
// Mistura de várias capturas (uma por programa)
// ---------------------------------------------------------------------------

struct Capture {
    /// Executável (pra o volume por programa do mixer)
    exe: String,
    client: AudioClient,
    capture: AudioCaptureClient,
    _event: Handle,
    queue: VecDeque<u8>,
    primed: bool,
}

impl Capture {
    fn open(pid: u32, exe: String) -> Result<Self, Box<dyn std::error::Error>> {
        let mut client = AudioClient::new_application_loopback_client(pid, true)?;
        // 100 ms de buffer: a mistura lê a cada ~10-15 ms sem esperar evento
        let mode = StreamMode::EventsShared { autoconvert: true, buffer_duration_hns: 1_000_000 };
        client.initialize_client(&format(), Direction::Capture, mode, None)?;
        let event = client.set_get_eventhandle()?;
        let capture = client.get_audiocaptureclient()?;
        client.start_stream()?;
        Ok(Self { exe, client, capture, _event: event, queue: VecDeque::with_capacity(MAX_QUEUE_BYTES), primed: false })
    }

    /// Lê tudo o que chegou (cada leitura traz um pacote só).
    fn drain(&mut self) -> Result<(), wasapi::WasapiError> {
        for _ in 0..64 {
            let before = self.queue.len();
            self.capture.read_from_device_to_deque(&mut self.queue)?;
            if self.queue.len() == before {
                break;
            }
        }
        Ok(())
    }

    /// Soma até 10 ms desta captura em `mix`, com o volume do programa. Devolve o pico
    /// antes do volume (o medidor mostra se o programa tem som, mesmo no mudo).
    fn mix_into(&mut self, mix: &mut [f32], gain: f32) -> f32 {
        if !self.primed {
            if self.queue.len() < PRIME_BYTES {
                return 0.0;
            }
            self.primed = true;
        }
        let n = self.queue.len().min(BYTES_PER_FRAME) / 8 * 8; // quadros estéreo inteiros
        let bytes: Vec<u8> = self.queue.drain(..n).collect();
        let mut peak = 0f32;
        for (acc, b) in mix.iter_mut().zip(bytes.chunks_exact(4)) {
            let s = f32::from_le_bytes([b[0], b[1], b[2], b[3]]);
            peak = peak.max(s.abs());
            *acc += s * gain;
        }
        if n < BYTES_PER_FRAME {
            self.primed = false; // acabou o som (ou atrasou): espera juntar de novo
        }
        peak
    }
}

impl Drop for Capture {
    fn drop(&mut self) {
        self.client.stop_stream().ok();
    }
}

/// Captura aberta numa thread auxiliar, entregue pra thread da mistura.
/// Os objetos do WASAPI aqui são do modelo multithread (MTA): podem trocar de thread.
struct Opened(u32, Capture);
unsafe impl Send for Opened {}

enum Msg {
    /// Programas que devem estar na trilha agora
    Want(HashSet<u32>),
    Opened(Opened),
}

/// Estado dividido entre a mistura e quem abre as capturas.
#[derive(Default)]
struct Shared {
    /// Capturas funcionando (a mistura mantém)
    active: HashSet<u32>,
    /// Abrindo agora, desde quando
    opening: HashMap<u32, Instant>,
    /// Não abriu: só tenta de novo depois desse horário
    retry_at: HashMap<u32, Instant>,
}

/// Abrir a captura de um programa às vezes trava pra sempre dentro do Windows (o pedido
/// fica esperando uma resposta que não vem). Por isso cada uma abre na sua própria thread,
/// com limite de tempo: se travar, aquele programa fica de fora e o resto do som segue.
const OPEN_TIMEOUT: Duration = Duration::from_secs(5);
const HUNG_RETRY: Duration = Duration::from_secs(600);

fn spawn_manager(pick: Pick, stop: Arc<AtomicBool>, shared: Arc<std::sync::Mutex<Shared>>, tx: std::sync::mpsc::Sender<Msg>) {
    let _ = std::thread::Builder::new().name(format!("fazol-audio-lista-{pick:?}")).spawn(move || {
        let _ = wasapi::initialize_mta().ok();
        let own = std::process::id();
        while !stop.load(Ordering::Relaxed) {
            match wanted(pick, own) {
                Ok(want) => {
                    let mut to_open = Vec::new();
                    {
                        let mut s = shared.lock().unwrap();
                        let now = Instant::now();
                        s.retry_at.retain(|_, at| *at > now);
                        let hung: Vec<u32> = s.opening.iter().filter(|(_, t)| t.elapsed() > OPEN_TIMEOUT).map(|(p, _)| *p).collect();
                        for pid in hung {
                            s.opening.remove(&pid);
                            s.retry_at.insert(pid, now + HUNG_RETRY);
                            log::warn!("áudio ({pick:?}): processo {pid} travou ao abrir a captura; fica de fora");
                        }
                        for &pid in &want {
                            if !s.active.contains(&pid) && !s.opening.contains_key(&pid) && !s.retry_at.contains_key(&pid) {
                                s.opening.insert(pid, now);
                                to_open.push(pid);
                            }
                        }
                    }
                    if tx.send(Msg::Want(want)).is_err() {
                        return; // a mistura acabou
                    }
                    for pid in to_open {
                        spawn_opener(pick, pid, shared.clone(), tx.clone());
                    }
                }
                Err(e) => log::warn!("áudio ({pick:?}): não consegui listar os programas com som: {e}"),
            }
            let until = Instant::now() + REFRESH_EVERY;
            while Instant::now() < until && !stop.load(Ordering::Relaxed) {
                std::thread::sleep(Duration::from_millis(100));
            }
        }
    });
}

fn spawn_opener(pick: Pick, pid: u32, shared: Arc<std::sync::Mutex<Shared>>, tx: std::sync::mpsc::Sender<Msg>) {
    let _ = std::thread::Builder::new().name(format!("fazol-audio-abre-{pid}")).spawn(move || {
        let _ = wasapi::initialize_mta().ok();
        let result = Capture::open(pid, exe_of(pid));
        let mut s = shared.lock().unwrap();
        if s.opening.remove(&pid).is_none() {
            return; // demorou demais e já foi dado como travado
        }
        match result {
            Ok(c) => {
                drop(s);
                log::info!("áudio ({pick:?}): capturando o processo {pid}");
                let _ = tx.send(Msg::Opened(Opened(pid, c)));
            }
            Err(e) => {
                s.retry_at.insert(pid, Instant::now() + RETRY_AFTER);
                log::warn!("áudio ({pick:?}): processo {pid} sem captura: {e}");
            }
        }
    });
}

fn run_mixer(source: &NativeAudioSource, stop: &Arc<AtomicBool>, pick: Pick) -> Result<(), Box<dyn std::error::Error>> {
    let shared = Arc::new(std::sync::Mutex::new(Shared::default()));
    let (tx, rx) = std::sync::mpsc::channel();
    spawn_manager(pick, stop.clone(), shared.clone(), tx);
    log::info!("áudio ({pick:?}): começou");

    let mut captures: HashMap<u32, Capture> = HashMap::new();
    let mut want: HashSet<u32> = HashSet::new();
    let live_track = !matches!(pick, Pick::Discord);
    let start = Instant::now();
    let mut emitted: u64 = 0;
    // Pra o log: pico de som de cada programa nos últimos 10 s
    let mut peaks: HashMap<u32, f32> = HashMap::new();
    let mut last_report = Instant::now();

    while !stop.load(Ordering::Relaxed) {
        let before: HashSet<u32> = captures.keys().copied().collect();
        while let Ok(msg) = rx.try_recv() {
            match msg {
                Msg::Want(w) => {
                    captures.retain(|pid, _| w.contains(pid));
                    want = w;
                }
                Msg::Opened(Opened(pid, c)) => {
                    if want.contains(&pid) {
                        captures.insert(pid, c);
                    }
                }
            }
        }

        captures.retain(|pid, c| match c.drain() {
            Ok(_) => {
                if c.queue.len() > MAX_QUEUE_BYTES {
                    let extra = (c.queue.len() - MAX_QUEUE_BYTES) / 8 * 8;
                    c.queue.drain(..extra);
                }
                true
            }
            Err(e) => {
                log::info!("áudio ({pick:?}): processo {pid} parou: {e}");
                false
            }
        });
        if captures.len() != before.len() || captures.keys().any(|p| !before.contains(p)) {
            shared.lock().unwrap().active = captures.keys().copied().collect();
        }

        // Um quadro de 10 ms por 10 ms de relógio (mesmo em silêncio: a trilha nunca para)
        let due = (start.elapsed().as_millis() / 10) as u64;
        if due > emitted + 20 {
            emitted = due - 1; // a thread travou: não tenta recuperar o atraso todo
        }
        while emitted < due {
            let mut mix = vec![0f32; SAMPLES_PER_FRAME];
            let mut app_peaks: Vec<(String, f32)> = Vec::with_capacity(captures.len());
            for (pid, c) in captures.iter_mut() {
                // As vozes (clipes) não passam pelo mixer da live
                let gain = if live_track { control().app(&c.exe) } else { 1.0 };
                let peak = c.mix_into(&mut mix, gain);
                let e = peaks.entry(*pid).or_default();
                *e = e.max(peak);
                if live_track {
                    app_peaks.push((c.exe.clone(), peak));
                }
            }
            if live_track {
                let peak = apply_master(&mut mix);
                control().record(peak, &app_peaks);
            }
            send(source, mix.into_iter().map(to_i16).collect());
            emitted += 1;
        }
        if last_report.elapsed() >= Duration::from_secs(10) {
            last_report = Instant::now();
            let mut list: Vec<String> = captures.keys().map(|p| format!("{p}={:.3}", peaks.get(p).copied().unwrap_or(0.0))).collect();
            list.sort();
            log::info!("áudio ({pick:?}): {} programa(s), pico em 10 s: [{}]", captures.len(), list.join(" "));
            peaks.clear();
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Programas com som e a árvore de processos
// ---------------------------------------------------------------------------

struct Proc {
    parent: u32,
    exe: String,
}

/// Processos que devem entrar na trilha agora.
fn wanted(pick: Pick, own: u32) -> windows::core::Result<HashSet<u32>> {
    let procs = processes();
    let sessions = session_pids()?;
    let candidates: HashSet<u32> = sessions
        .into_iter()
        .filter(|&pid| {
            if in_tree(&procs, pid, own) {
                return false;
            }
            let discord = is_discord(&procs, pid);
            match pick {
                Pick::AllButDiscord | Pick::All => !discord,
                Pick::Discord => discord,
                Pick::Game(game) => in_tree(&procs, pid, game),
            }
        })
        .collect();
    // A captura "incluir" já pega os filhos: tira quem tem um ancestral na lista
    Ok(candidates
        .iter()
        .copied()
        .filter(|&pid| !ancestors(&procs, pid).any(|a| candidates.contains(&a)))
        .collect())
}

fn ancestors(procs: &HashMap<u32, Proc>, pid: u32) -> impl Iterator<Item = u32> + '_ {
    let mut seen = HashSet::new();
    let mut current = pid;
    std::iter::from_fn(move || {
        let parent = procs.get(&current)?.parent;
        if parent == 0 || !seen.insert(parent) || !procs.contains_key(&parent) {
            return None;
        }
        current = parent;
        Some(parent)
    })
    .take(32)
}

fn in_tree(procs: &HashMap<u32, Proc>, pid: u32, root: u32) -> bool {
    pid == root || ancestors(procs, pid).any(|a| a == root)
}

fn is_discord(procs: &HashMap<u32, Proc>, pid: u32) -> bool {
    let named = |p: u32| procs.get(&p).is_some_and(|x| DISCORD_EXES.contains(&x.exe.as_str()));
    named(pid) || ancestors(procs, pid).any(named)
}

fn processes() -> HashMap<u32, Proc> {
    use windows::Win32::Foundation::CloseHandle;
    use windows::Win32::System::Diagnostics::ToolHelp::{
        CreateToolhelp32Snapshot, Process32FirstW, Process32NextW, PROCESSENTRY32W, TH32CS_SNAPPROCESS,
    };
    let mut map = HashMap::new();
    unsafe {
        let Ok(snap) = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) else {
            return map;
        };
        let mut entry = PROCESSENTRY32W { dwSize: std::mem::size_of::<PROCESSENTRY32W>() as u32, ..Default::default() };
        let mut ok = Process32FirstW(snap, &mut entry).is_ok();
        while ok {
            let len = entry.szExeFile.iter().position(|&c| c == 0).unwrap_or(entry.szExeFile.len());
            let exe = String::from_utf16_lossy(&entry.szExeFile[..len]).to_lowercase();
            map.insert(entry.th32ProcessID, Proc { parent: entry.th32ParentProcessID, exe });
            ok = Process32NextW(snap, &mut entry).is_ok();
        }
        let _ = CloseHandle(snap);
    }
    map
}

/// Processos com sessão de áudio em qualquer saída de som ativa.
fn session_pids() -> windows::core::Result<HashSet<u32>> {
    use windows::core::Interface;
    use windows::Win32::Media::Audio::{
        eRender, AudioSessionStateExpired, IAudioSessionControl2, IAudioSessionManager2, IMMDeviceEnumerator,
        MMDeviceEnumerator, DEVICE_STATE_ACTIVE,
    };
    use windows::Win32::System::Com::{CoCreateInstance, CLSCTX_ALL};
    let mut pids = HashSet::new();
    unsafe {
        let enumerator: IMMDeviceEnumerator = CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL)?;
        let devices = enumerator.EnumAudioEndpoints(eRender, DEVICE_STATE_ACTIVE)?;
        for i in 0..devices.GetCount()? {
            let Ok(device) = devices.Item(i) else { continue };
            let Ok(manager) = device.Activate::<IAudioSessionManager2>(CLSCTX_ALL, None) else { continue };
            let Ok(list) = manager.GetSessionEnumerator() else { continue };
            for j in 0..list.GetCount().unwrap_or(0) {
                let Ok(control) = list.GetSession(j) else { continue };
                if control.GetState().map_or(true, |s| s == AudioSessionStateExpired) {
                    continue;
                }
                let Ok(control2) = control.cast::<IAudioSessionControl2>() else { continue };
                if let Ok(pid) = control2.GetProcessId() {
                    if pid != 0 {
                        pids.insert(pid);
                    }
                }
            }
        }
    }
    Ok(pids)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Mostra quem entra em cada trilha e o pico de som de 2 s de cada programa.
    #[test]
    #[ignore] // depende dos programas abertos no PC
    fn lista_programas_com_som() {
        let _ = wasapi::initialize_mta().ok();
        let procs = processes();
        let name = |p: &u32| procs.get(p).map(|x| x.exe.clone()).unwrap_or_default();
        for pick in [Pick::AllButDiscord, Pick::Discord] {
            let mut caps: Vec<(u32, Capture)> = wanted(pick, std::process::id())
                .unwrap()
                .into_iter()
                .filter_map(|p| Capture::open(p, exe_of(p)).ok().map(|c| (p, c)))
                .collect();
            let mut stats: HashMap<u32, (usize, f32)> = HashMap::new();
            let until = Instant::now() + Duration::from_secs(3);
            while Instant::now() < until {
                for (p, c) in caps.iter_mut() {
                    let _ = c.drain();
                    let bytes: Vec<u8> = c.queue.drain(..).collect();
                    let peak = bytes.chunks_exact(4).map(|b| f32::from_le_bytes([b[0], b[1], b[2], b[3]]).abs()).fold(0f32, f32::max);
                    let e = stats.entry(*p).or_default();
                    e.0 += bytes.len();
                    e.1 = e.1.max(peak);
                }
                std::thread::sleep(Duration::from_millis(10));
            }
            println!("{pick:?} (3 s = 1152000 bytes esperados):");
            for (p, (n, peak)) in &stats {
                println!("  {p} ({}): {n} bytes, pico {peak:.3}", name(p));
            }
        }
    }
}
