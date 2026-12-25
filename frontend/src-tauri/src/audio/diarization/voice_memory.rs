use super::super::voice_memory_model as model;
use super::*;
use ring::digest::{digest, SHA256};

const MAX_PROFILES: usize = 24;
const MAX_STORE: usize = 192 * 1024;
const ACCOUNT: &str = "local-profiles-v1";
const MODEL_URL: &str = "https://huggingface.co/csukuangfj/speaker-embedding-models/resolve/0743f301363dec56491a490f6d6cbc9d67f9a3bf/3dspeaker_speech_campplus_sv_en_voxceleb_16k.onnx";
static MEMORY: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());
static PENDING: Mutex<Option<Pending>> = Mutex::new(None);

#[derive(Serialize, Deserialize)]
pub(super) struct Review {
    turns: Vec<(u64, u64)>,
    name: Option<String>,
}

fn generic(id: &str) -> String {
    format!("Speaker {}", id.strip_prefix("speaker-").unwrap_or(id))
}
fn scope<'a>(turns: &'a [Turn], group: &'a str) -> impl Iterator<Item = (u64, u64)> + 'a {
    turns
        .iter()
        .filter(move |t| t.speaker == group)
        .map(|t| (t.start, t.end))
}

pub(super) fn retain_review_scope(
    names: &mut BTreeMap<String, String>,
    reviews: &mut BTreeMap<String, Review>,
    turns: &[Turn],
) {
    reviews.retain(|id, review| {
        let keep = !review.turns.is_empty() && scope(turns, id).eq(review.turns.iter().copied());
        if !keep
            && review
                .name
                .as_ref()
                .is_some_and(|name| names.get(id) == Some(name))
        {
            names.insert(id.clone(), generic(id));
        }
        keep
    });
}

#[derive(Debug)]
struct VoiceError(&'static str);
impl std::fmt::Display for VoiceError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.0)
    }
}
impl std::error::Error for VoiceError {}
fn safe_error(e: anyhow::Error) -> String {
    e.downcast_ref::<VoiceError>()
        .map_or(
            "Voice review is unavailable. You can still name speakers manually.",
            |e| e.0,
        )
        .into()
}
fn new_id() -> String {
    uuid::Uuid::new_v4().to_string()
}

#[derive(Serialize, Deserialize)]
struct Profile {
    name: String,
    voice: Vec<f32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    enrollment_scope: Option<String>,
}
#[derive(Serialize, Deserialize)]
struct Store {
    version: String,
    revision: String,
    paused: bool,
    profiles: BTreeMap<String, Profile>,
}
impl Store {
    fn empty() -> Self {
        Self {
            version: model::VERSION.into(),
            revision: String::new(),
            paused: false,
            profiles: BTreeMap::new(),
        }
    }

    fn validate(&self) -> Result<()> {
        ensure!(
            self.version == model::VERSION && self.profiles.len() <= MAX_PROFILES,
            VoiceError("Saved voices need re-enrollment.")
        );
        for p in self.profiles.values() {
            speaker_name(&p.name)?;
            ensure!(
                p.voice.len() == model::DIM
                    && p.voice.iter().all(|v| v.is_finite())
                    && (dot(&p.voice, &p.voice) - 1.).abs() < 0.01,
                VoiceError("Saved voices need re-enrollment.")
            );
        }
        Ok(())
    }

    fn enroll(&mut self, name: String, voice: Vec<f32>, enrollment_scope: String) -> Result<()> {
        ensure!(!self.profiles.values().any(|p| p.voice == voice || p.enrollment_scope.as_ref() == Some(&enrollment_scope)),
            VoiceError("This voice sample is already remembered. Forget the existing profile to replace it."));
        self.profiles.insert(
            new_id(),
            Profile {
                name,
                voice,
                enrollment_scope: Some(enrollment_scope),
            },
        );
        Ok(())
    }
}

fn service<R: Runtime>(app: &AppHandle<R>) -> Result<String> {
    let dir = app.path().app_data_dir()?;
    let key = digest(&SHA256, dir.as_os_str().as_encoded_bytes());
    Ok(format!(
        "{}.voice-memory.{}",
        app.config().identifier,
        URL_SAFE_NO_PAD.encode(key.as_ref())
    ))
}

async fn keychain<T: Send + 'static>(f: impl FnOnce() -> Result<T> + Send + 'static) -> Result<T> {
    tokio::task::spawn_blocking(move || {
        use security_framework::os::macos::keychain::SecKeychain;
        let _guard = crate::utils::KEYCHAIN_INTERACTION_LOCK
            .lock()
            .map_err(|_| VoiceError("Voice storage unavailable."))?;
        let _quiet = SecKeychain::disable_user_interaction()
            .map_err(|_| VoiceError("Voice storage unavailable without a Keychain prompt."))?;
        f()
    })
    .await?
}

fn read_store(service: &str) -> Result<Store> {
    use security_framework::passwords::get_generic_password;
    match get_generic_password(service, ACCOUNT) {
        Ok(bytes) => {
            ensure!(
                bytes.len() <= MAX_STORE,
                VoiceError("Saved voices are unreadable.")
            );
            let store: Store = serde_json::from_slice(&bytes)
                .map_err(|_| VoiceError("Saved voices are unreadable."))?;
            store.validate()?;
            Ok(store)
        }
        Err(e) if e.code() == -25300 => Ok(Store::empty()),
        Err(_) => Err(VoiceError(
            "Voice storage unavailable. You can still name speakers manually.",
        )
        .into()),
    }
}

fn clear_pending() {
    *PENDING.lock().unwrap() = None;
}

fn write_store(service: &str, store: &mut Store) -> Result<()> {
    store.revision = new_id();
    store.validate()?;
    let bytes = serde_json::to_vec(store)?;
    ensure!(
        bytes.len() <= MAX_STORE,
        VoiceError("Saved voice storage is full.")
    );
    security_framework::passwords::set_generic_password(service, ACCOUNT, &bytes)
        .map_err(|_| VoiceError("Could not update saved voices in Keychain."))?;
    clear_pending();
    Ok(())
}

#[derive(Deserialize)]
#[serde(rename_all = "snake_case", tag = "kind")]
pub(crate) enum MemorySetting {
    Pause { paused: bool },
    Forget { id: String },
    ForgetAll,
}
#[derive(Serialize)]
pub(crate) struct MemorySettings {
    paused: bool,
    profiles: Vec<(String, String)>,
}
impl From<Store> for MemorySettings {
    fn from(s: Store) -> Self {
        Self {
            paused: s.paused,
            profiles: s.profiles.into_iter().map(|(id, p)| (id, p.name)).collect(),
        }
    }
}

#[tauri::command]
pub(crate) async fn speaker_memory_settings<R: Runtime>(
    app: AppHandle<R>,
    action: Option<MemorySetting>,
) -> Result<MemorySettings, String> {
    async {
        let _serial = MEMORY.lock().await;
        let service = service(&app)?;
        keychain(move || {
            if matches!(&action, Some(MemorySetting::ForgetAll)) {
                match security_framework::passwords::delete_generic_password(&service, ACCOUNT) {
                    Ok(()) => (),
                    Err(e) if e.code() == -25300 => (),
                    Err(_) => {
                        return Err(
                            VoiceError("Could not delete saved voices from Keychain.").into()
                        )
                    }
                }
                clear_pending();
                return Ok(Store::empty().into());
            }
            let mut store = read_store(&service)?;
            if let Some(action) = action {
                match action {
                    MemorySetting::Pause { paused } => store.paused = paused,
                    MemorySetting::Forget { id } => {
                        store.profiles.remove(&id);
                    }
                    MemorySetting::ForgetAll => unreachable!(),
                }
                write_store(&service, &mut store)?;
            }
            Ok(store.into())
        })
        .await
    }
    .await
    .map_err(safe_error)
}

async fn model_path<R: Runtime>(
    app: &AppHandle<R>,
    setup: bool,
    cancel: &CancellationToken,
) -> Result<PathBuf> {
    let dir = app.path().app_local_data_dir()?.join("speaker-models");
    let path = dir.join("campplus-voxceleb-357a834f.onnx");
    if tokio::fs::symlink_metadata(&path)
        .await
        .is_ok_and(|m| m.is_file() && m.len() == model::SIZE as u64)
    {
        let checked = path.clone();
        if tokio::task::spawn_blocking(move || {
            std::fs::read(checked).is_ok_and(|b| model::verify(&b).is_ok())
        })
        .await?
        {
            return Ok(path);
        }
    }
    ensure!(
        setup,
        VoiceError(
            "The local voice model is missing or damaged. Set it up by remembering a voice again."
        )
    );
    tokio::select! {
        _ = cancel.cancelled() => Err(VoiceError("Voice review cancelled.").into()),
        result = async {
            use tokio::io::AsyncWriteExt;
            tokio::fs::create_dir_all(&dir).await?;
            let scratch = tempfile::tempdir_in(&dir)?;
            let tmp = scratch.path().join("model.onnx");
            let mut response = reqwest::Client::builder().timeout(Duration::from_secs(120)).build()?.get(MODEL_URL).send().await?.error_for_status()?;
            let mut bytes = Vec::with_capacity(model::SIZE);
            while let Some(part) = response.chunk().await? {
                ensure!(part.len() <= model::SIZE - bytes.len(), "Voice model exceeds expected size.");
                bytes.extend_from_slice(&part);
            }
            model::verify(&bytes)?;
            let mut output = tokio::fs::File::create(&tmp).await?;
            output.write_all(&bytes).await?;
            output.sync_all().await?;
            tokio::fs::rename(tmp, &path).await?;
            Ok(path)
        } => result,
    }
}

struct Saved {
    analysis: Analysis,
    file: PathBuf,
    revision: String,
}

pub(super) fn review_timeline(a: &Analysis) -> Result<Vec<u8>> {
    Ok(serde_json::to_vec(&(
        &a.audio, &a.turns, a.stream, a.clock, &a.source,
    ))?)
}

fn consent_revision(meeting_id: &str, a: &Analysis) -> Result<String> {
    let payload = (
        meeting_id,
        review_timeline(a)?,
        &a.names,
        a.voice_consent_revision,
    );
    Ok(URL_SAFE_NO_PAD.encode(digest(&SHA256, &serde_json::to_vec(&payload)?).as_ref()))
}

fn consent_token(revision: &str, group: &str, displayed_name: &str) -> Result<String> {
    Ok(URL_SAFE_NO_PAD.encode(
        digest(
            &SHA256,
            &serde_json::to_vec(&(revision, group, displayed_name))?,
        )
        .as_ref(),
    ))
}

fn manually_named(a: &Analysis, group: &str) -> bool {
    !a.voice_reviews.contains_key(group)
        && scope(&a.turns, group).next().is_some()
        && a.names
            .get(group)
            .is_some_and(|name| *name != generic(group))
}

pub(super) fn enrollment_tokens(
    meeting_id: &str,
    a: &Analysis,
) -> Result<BTreeMap<String, String>> {
    let revision = consent_revision(meeting_id, a)?;
    display_names(&a.visible_names())
        .into_iter()
        .filter(|(group, _)| manually_named(a, group))
        .map(|(group, name)| Ok((group.clone(), consent_token(&revision, &group, &name)?)))
        .collect()
}

fn consented_name(
    meeting_id: &str,
    analysis: &Analysis,
    speaker_id: &str,
    displayed_name: &str,
    analysis_token: &str,
) -> Result<String> {
    let changed = VoiceError("The speaker changed. Review the speaker and confirm consent again.");
    ensure!(
        consent_token(
            &consent_revision(meeting_id, analysis)?,
            speaker_id,
            displayed_name
        )? == analysis_token,
        changed
    );
    ensure!(
        display_names(&analysis.visible_names())
            .get(speaker_id)
            .is_some_and(|name| name == displayed_name),
        changed
    );
    let name = analysis
        .names
        .get(speaker_id)
        .filter(|name| **name != generic(speaker_id))
        .ok_or(VoiceError(
            "Name this speaker manually before remembering their voice.",
        ))?;
    ensure!(
        manually_named(analysis, speaker_id),
        VoiceError("Choose a manually named speaker with saved speech.")
    );
    Ok(name.clone())
}
async fn saved(connection: &mut SqliteConnection, id: &str) -> Result<Saved> {
    let (folder, clock, json) = meeting(&mut *connection, id).await?;
    let file = audio_path(folder.as_deref())?;
    let a =
        read_analysis(json.as_deref()).ok_or(VoiceError("Analyze this saved meeting first."))?;
    let legacy = clock.is_none() && legacy_batch(folder.as_deref());
    ensure!(
        a.version == assets::PACK
            && a.audio == identify_file(&file)?
            && aligned(&a, clock.as_deref(), legacy),
        VoiceError("Analyze this saved meeting with aligned audio first.")
    );
    let subject = (
        &a.audio, &a.turns, a.stream, a.clock, &clock, &folder, &a.source,
    );
    let revision = URL_SAFE_NO_PAD.encode(digest(&SHA256, &serde_json::to_vec(&subject)?).as_ref());
    Ok(Saved {
        analysis: a,
        file,
        revision,
    })
}

fn can_propose(a: &Analysis, group: &str) -> bool {
    a.names
        .get(group)
        .is_some_and(|name| *name == generic(group))
        && !a.voice_reviews.contains_key(group)
        && !assigned_speakers(a).any(|id| id == group)
        && a.turns.iter().any(|t| t.speaker == group)
}

pub(super) fn confirmed_groups(a: &Analysis) -> Vec<String> {
    a.voice_reviews
        .iter()
        .filter(|(group, review)| {
            review
                .name
                .as_ref()
                .is_some_and(|name| a.names.get(*group) == Some(name))
        })
        .map(|(g, _)| g.clone())
        .collect()
}

struct VoiceJob<'a, R: Runtime> {
    app: &'a AppHandle<R>,
    id: &'a str,
    guard: Option<JobGuard>,
}
impl<R: Runtime> Drop for VoiceJob<'_, R> {
    fn drop(&mut self) {
        drop(self.guard.take());
        let _ = self
            .app
            .emit("speaker-progress", status(self.id, "skipped"));
    }
}

fn job<'a, R: Runtime>(
    app: &'a AppHandle<R>,
    id: &'a str,
) -> Result<(CancellationToken, VoiceJob<'a, R>)> {
    let mut active = ACTIVE.lock().unwrap();
    ensure!(
        !transcription_busy() && active.is_none(),
        VoiceError("Wait for recording and speaker analysis to finish.")
    );
    let cancel = activate(&mut active, id);
    drop(active);
    publish(app, id, "preparing", 0, None, None);
    Ok((
        cancel,
        VoiceJob {
            app,
            id,
            guard: Some(JobGuard),
        },
    ))
}

type Window = (usize, usize);
type Evidence = BTreeMap<String, Vec<(Vec<f32>, Window)>>;
const MAX_PCM_BYTES: u64 = 1800 * 16000 * 4 + 256;
const MAX_REQUEST_BYTES: u64 = 2 * 1024 * 1024;

#[derive(Serialize, Deserialize)]
struct EvidenceRequest {
    turns: Vec<Turn>,
    only: Option<String>,
}

async fn evidence(
    s: &Saved,
    path: PathBuf,
    only: Option<String>,
    cancel: &CancellationToken,
) -> Result<Evidence> {
    let scratch = tempfile::tempdir()?;
    let wav = scratch.path().join("voice-review.wav");
    let seconds = decode(
        &s.file,
        &wav,
        s.analysis.stream.context("Missing audio clock")?,
        cancel,
        |_| {},
    )
    .await?;
    ensure!(
        seconds <= 1800.0,
        VoiceError("Voice review supports saved recordings up to 30 minutes.")
    );
    let input = serde_json::to_vec(&EvidenceRequest {
        turns: s.analysis.turns.clone(),
        only,
    })?;
    ensure!(
        input.len() as u64 <= MAX_REQUEST_BYTES,
        VoiceError("Too many speaker turns for voice review.")
    );
    let request = scratch.path().join("scope.json");
    tokio::fs::write(&request, input).await?;
    let mut child = tokio::process::Command::new(std::env::current_exe()?);
    child
        .arg("--local-voice-evidence")
        .arg(path)
        .arg(wav)
        .arg(request)
        .env_clear();
    let bytes = worker::capture(child, cancel, Duration::from_secs(120), |_| {})
        .await
        .map_err(|_| VoiceError("Voice review did not finish. Existing labels were kept."))?;
    let evidence: Evidence = serde_json::from_slice(&bytes)?;
    ensure!(
        evidence.len() <= 48
            && evidence.iter().all(|(id, windows)| {
                s.analysis.names.contains_key(id)
                    && windows.len() <= 8
                    && windows.iter().all(|(v, (a, b))| {
                        b > a
                            && b - a >= 32000
                            && b - a <= 64000
                            && *b <= 1800 * 16000
                            && v.len() == model::DIM
                            && v.iter().all(|x| x.is_finite())
                            && (dot(v, v) - 1.).abs() < 0.01
                    })
            }),
        "Invalid voice worker response."
    );
    Ok(evidence)
}

pub(crate) fn voice_evidence_worker(args: impl Iterator<Item = std::ffi::OsString>) -> ! {
    use std::io::{Read, Write};
    fn execute(args: impl Iterator<Item = std::ffi::OsString>) -> Result<()> {
        let mut args = args.take(4).map(PathBuf::from);
        let (Some(path), Some(wav), Some(request), None) =
            (args.next(), args.next(), args.next(), args.next())
        else {
            anyhow::bail!("Invalid voice worker request");
        };
        ensure!([&path, &wav, &request].iter().all(|p| p.is_absolute()));
        ensure!(std::fs::metadata(&wav)?.len() <= MAX_PCM_BYTES);
        let reader = std::fs::File::open(request)?.take(MAX_REQUEST_BYTES + 1);
        let EvidenceRequest { turns, only } = serde_json::from_reader(reader)?;
        let audio = crate::audio::decoder::decode_audio_file(&wav)?;
        ensure!(
            audio.sample_rate == 16000
                && audio.channels == 1
                && audio.samples.len() <= 1800 * 16000,
            "Unexpected voice PCM"
        );
        let mut model = model::Model::open(&path)?;
        let samples = &audio.samples;
        let timeline = Timeline::from_turns(turns);
        let groups: BTreeSet<_> = timeline
            .turns()
            .iter()
            .map(|t| t.speaker.as_str())
            .collect();
        ensure!(
            groups.len() <= 48,
            VoiceError("Too many speaker groups for voice review.")
        );
        let mut windows: BTreeMap<String, Vec<Window>> = BTreeMap::new();
        let frames = samples.len() / 320;
        let mut start = 0;
        let mut owner = None;
        for i in 0..=frames {
            let group = if i == frames {
                None
            } else {
                match timeline.attribute(i as f64 / 50., (i + 1) as f64 / 50.) {
                    Attribution::Speaker(g) if only.as_deref().is_none_or(|wanted| g == wanted) => {
                        Some(g)
                    }
                    _ => None,
                }
            };
            if group == owner {
                continue;
            }
            if let Some(id) = owner {
                let mut a = start + 5;
                let b = i.saturating_sub(5);
                while a + 100 <= b {
                    let stop = (a + 200).min(b);
                    windows
                        .entry(id.to_owned())
                        .or_default()
                        .push((a * 320, stop * 320));
                    a = stop + 40;
                }
            }
            start = i;
            owner = group;
        }
        let mut result = Evidence::new();
        for (id, intervals) in windows {
            let usable: Vec<_> = uniform(&intervals, 24)
                .into_iter()
                .filter(|(a, b)| quality(&samples[*a..*b]))
                .collect();
            let mut items = Vec::new();
            for (a, b) in uniform(&usable, 8) {
                if let Some(v) = normal(model.embed(&samples[a..b])?) {
                    items.push((v, (a, b)));
                }
            }
            result.insert(id, items);
        }
        let mut stdout = std::io::stdout().lock();
        serde_json::to_writer(&mut stdout, &result)?;
        stdout.flush()?;
        Ok(())
    }
    let status = if execute(args).is_ok() { 0 } else { 1 };
    // ORT 1.22 can abort in global shutdown on this host. This fenced worker
    // has flushed its reply and owns no persistent writes or app state.
    extern "C" {
        fn _exit(status: std::ffi::c_int) -> !;
    }
    // SAFETY: POSIX _exit accepts either status and runs no global destructors.
    unsafe { _exit(status) }
}

fn uniform<T: Copy>(pool: &[T], cap: usize) -> Vec<T> {
    if pool.len() <= cap {
        return pool.to_vec();
    }
    (0..cap)
        .map(|i| pool[i * (pool.len() - 1) / (cap - 1)])
        .collect()
}

fn quality(xs: &[f32]) -> bool {
    let energy: f64 = xs.iter().map(|&x| (f64::from(x) * 32768.).powi(2)).sum();
    energy.is_finite()
        && energy >= xs.len() as f64 * 10_000.
        && xs.iter().filter(|x| x.abs() * 32768. >= 32760.).count() * 100 < xs.len()
}

fn dot(a: &[f32], b: &[f32]) -> f64 {
    a.iter()
        .zip(b)
        .map(|(x, y)| f64::from(*x) * f64::from(*y))
        .sum()
}
fn normal(mut v: Vec<f32>) -> Option<Vec<f32>> {
    let norm = dot(&v, &v).sqrt();
    if v.len() != model::DIM || !norm.is_finite() || norm <= 0. {
        return None;
    }
    v.iter_mut()
        .for_each(|x| *x = (f64::from(*x) / norm) as f32);
    Some(v)
}

fn average(bank: &[(Vec<f32>, Window)]) -> Option<Vec<f32>> {
    if bank.len() < 3 {
        return None;
    }
    normal(
        (0..model::DIM)
            .map(|i| bank.iter().map(|(v, _)| f64::from(v[i])).sum::<f64>() as f32)
            .collect(),
    )
}

fn rank<'a>(v: &[f32], store: &'a Store) -> Option<(&'a str, f64)> {
    let mut ranks: Vec<_> = store
        .profiles
        .iter()
        .map(|(id, p)| (id.as_str(), dot(v, &p.voice)))
        .collect();
    ranks.sort_by(|a, b| b.1.total_cmp(&a.1));
    let best = *ranks.first()?;
    (best.1 >= 0.50 && ranks.get(1).is_none_or(|r| best.1 - r.1 >= 0.18)).then_some(best)
}

fn proposals<'a>(ev: &'a Evidence, store: &'a Store) -> Vec<(&'a str, &'a str, Vec<Window>)> {
    let mut claims: BTreeMap<&str, Vec<_>> = BTreeMap::new();
    for (g, bank) in ev {
        let Some((id, score)) = average(bank).and_then(|v| rank(&v, store)) else {
            continue;
        };
        let windows: Vec<_> = bank
            .iter()
            .filter(|(v, _)| rank(v, store).is_some_and(|r| r.0 == id))
            .map(|(_, w)| *w)
            .collect();
        if windows.len() < (bank.len() * 2).div_ceil(3).max(2) {
            continue;
        }
        claims
            .entry(id)
            .or_default()
            .push((g.as_str(), score, windows));
    }
    claims
        .into_iter()
        .filter_map(|(id, mut claims)| {
            claims.sort_by(|a, b| b.1.total_cmp(&a.1));
            if claims.len() < 2 || claims[0].1 - claims[1].1 >= 0.18 {
                let (group, _, windows) = claims.remove(0);
                Some((group, id, windows))
            } else {
                None
            }
        })
        .collect()
}

#[tauri::command]
pub(crate) async fn speaker_remember<R: Runtime>(
    app: AppHandle<R>,
    state: State<'_, AppState>,
    meeting_id: String,
    speaker_id: String,
    displayed_name: String,
    analysis_token: String,
    consent: bool,
) -> Result<(), String> {
    async {
        ensure!(
            consent,
            VoiceError("Confirm that the speaker agreed before saving a voice profile.")
        );
        let service = service(&app)?;
        let revision = {
            let _serial = MEMORY.lock().await;
            let service = service.clone();
            keychain(move || {
                let s = read_store(&service)?;
                ensure!(
                    s.profiles.len() < MAX_PROFILES,
                    VoiceError("Forget a saved voice before adding another.")
                );
                Ok(s.revision)
            })
            .await?
        };
        let (cancel, _job) = job(&app, &meeting_id)?;
        let pool = state.db_manager.pool();
        let s = saved(&mut *pool.acquire().await?, &meeting_id).await?;
        let name = consented_name(
            &meeting_id,
            &s.analysis,
            &speaker_id,
            &displayed_name,
            &analysis_token,
        )?;
        let path = model_path(&app, true, &cancel).await?;
        let vectors = evidence(&s, path, Some(speaker_id.clone()), &cancel).await?;
        let voice = vectors
            .get(&speaker_id)
            .and_then(|v| average(v))
            .ok_or(VoiceError(
                "Not enough clean speech. Try a different saved meeting.",
            ))?;
        let _serial = MEMORY.lock().await;
        let mut tx = pool.begin_with("BEGIN IMMEDIATE").await?;
        let latest = saved(&mut *tx, &meeting_id).await?;
        ensure!(
            !cancel.is_cancelled() && s.revision == latest.revision,
            VoiceError("The speaker changed. Review it again before remembering.")
        );
        consented_name(
            &meeting_id,
            &latest.analysis,
            &speaker_id,
            &displayed_name,
            &analysis_token,
        )?;
        let enrollment_scope = URL_SAFE_NO_PAD.encode(
            digest(
                &SHA256,
                &serde_json::to_vec(&(
                    &latest.analysis.audio,
                    latest.analysis.stream,
                    scope(&latest.analysis.turns, &speaker_id).collect::<Vec<_>>(),
                ))?,
            )
            .as_ref(),
        );
        keychain(move || {
            let mut store = read_store(&service)?;
            ensure!(
                store.revision == revision && !cancel.is_cancelled(),
                VoiceError("Saved voices changed. Try again.")
            );
            store.enroll(name, voice, enrollment_scope)?;
            write_store(&service, &mut store)
        })
        .await
    }
    .await
    .map_err(safe_error)
}

#[derive(Serialize)]
pub(crate) struct Suggestion {
    id: String,
    group: String,
    name: String,
    examples: Vec<Window>,
}
#[derive(Serialize)]
pub(crate) struct Suggestions {
    proposals: Vec<Suggestion>,
    confirmed: Vec<String>,
    paused: bool,
}
struct Pending {
    meeting_id: String,
    revision: String,
    profile_revision: String,
    expires: std::time::Instant,
    entries: BTreeMap<String, (String, String)>,
}

#[tauri::command]
pub(crate) async fn speaker_memory_suggest<R: Runtime>(
    app: AppHandle<R>,
    state: State<'_, AppState>,
    meeting_id: String,
) -> Result<Suggestions, String> {
    async {
        let (cancel, _job) = job(&app, &meeting_id)?;
        let service = service(&app)?;
        let store = {
            let _serial = MEMORY.lock().await;
            clear_pending();
            let service = service.clone();
            keychain(move || read_store(&service)).await?
        };
        let pool = state.db_manager.pool();
        let s = saved(&mut *pool.acquire().await?, &meeting_id).await?;
        let confirmed = confirmed_groups(&s.analysis);
        if store.paused || store.profiles.is_empty() {
            return Ok(Suggestions {
                proposals: vec![],
                confirmed,
                paused: store.paused,
            });
        }
        let path = model_path(&app, false, &cancel).await?;
        let ev = evidence(&s, path, None, &cancel).await?;
        let _serial = MEMORY.lock().await;
        let store_revision = keychain(move || Ok(read_store(&service)?.revision)).await?;
        let latest = saved(&mut *pool.acquire().await?, &meeting_id).await?;
        ensure!(
            !cancel.is_cancelled()
                && store_revision == store.revision
                && latest.revision == s.revision,
            VoiceError("The meeting or saved voices changed. Find suggestions again.")
        );
        let mut pending = Pending {
            meeting_id: meeting_id.clone(),
            revision: s.revision,
            profile_revision: store.revision.clone(),
            expires: std::time::Instant::now() + Duration::from_secs(600),
            entries: BTreeMap::new(),
        };
        let proposals = proposals(&ev, &store)
            .into_iter()
            .filter(|(g, _, _)| can_propose(&latest.analysis, g))
            .map(|(g, p, examples)| {
                let id = new_id();
                pending.entries.insert(id.clone(), (g.into(), p.into()));
                Suggestion {
                    id,
                    group: g.into(),
                    name: store.profiles[p].name.clone(),
                    examples,
                }
            })
            .collect();
        *PENDING.lock().unwrap() = Some(pending);
        Ok::<_, anyhow::Error>(Suggestions {
            proposals,
            confirmed,
            paused: false,
        })
    }
    .await
    .map_err(safe_error)
}

#[derive(Deserialize)]
#[serde(rename_all = "snake_case", tag = "kind")]
pub(crate) enum ReviewAction {
    Confirm { id: String },
    Dismiss { id: String },
    Undo { group: String },
}

#[tauri::command]
pub(crate) async fn speaker_memory_review<R: Runtime>(
    app: AppHandle<R>,
    state: State<'_, AppState>,
    meeting_id: String,
    action: ReviewAction,
) -> Result<(), String> {
    async {
        ensure!(!transcription_busy(), VoiceError("Wait for recording and transcription to finish."));
        let _serial = MEMORY.lock().await;
        let mut tx = state.db_manager.pool().begin_with("BEGIN IMMEDIATE").await?;
        let Saved { mut analysis, revision, .. } = saved(&mut *tx, &meeting_id).await?;
        match action {
            ReviewAction::Undo { group } => {
                let old = analysis.voice_reviews.get(&group).and_then(|r| r.name.as_ref())
                    .ok_or(VoiceError("This group has no confirmation to undo."))?;
                ensure!(analysis.names.get(&group) == Some(old), VoiceError("A later edit already changed this name."));
                analysis.names.insert(group.clone(), generic(&group));
                analysis.voice_reviews.get_mut(&group).unwrap().name = None;
            }
            action => {
                let (id, confirm) = match action {
                    ReviewAction::Confirm { id } => (id, true), ReviewAction::Dismiss { id } => (id, false),
                    ReviewAction::Undo { .. } => unreachable!(),
                };
                let (group, profile, expected) = {
                    let guard = PENDING.lock().unwrap();
                    let entry = guard.as_ref().filter(|p| p.meeting_id == meeting_id && p.revision == revision && p.expires > std::time::Instant::now())
                        .ok_or(VoiceError("This suggestion expired or the meeting changed. Find suggestions again."))?;
                    let (g,p) = entry.entries.get(&id).ok_or(VoiceError("This suggestion is no longer available."))?;
                    (g.clone(), p.clone(), entry.profile_revision.clone())
                };
                ensure!(can_propose(&analysis, &group), VoiceError("A later edit already changed this group."));
                let service = service(&app)?;
                let label = keychain(move || {
                    let mut store = read_store(&service)?;
                    ensure!(!store.paused && store.revision == expected, VoiceError("Saved voices changed. Find suggestions again."));
                    let profile = store.profiles.remove(&profile).ok_or(VoiceError("This voice was forgotten."))?;
                    Ok(confirm.then_some(profile.name))
                }).await?;
                ensure!(saved(&mut *tx, &meeting_id).await?.revision == revision && !transcription_busy(),
                    VoiceError("The saved meeting changed. Review it again."));
                if let Some(name) = &label { analysis.names.insert(group.clone(), name.clone()); }
                let turns = scope(&analysis.turns, &group).collect();
                analysis.voice_reviews.insert(group, Review { turns, name: label });
            }
        }
        sqlx::query("UPDATE meeting_speaker_analysis SET analysis = ? WHERE meeting_id = ?")
            .bind(serde_json::to_string(&analysis)?).bind(&meeting_id).execute(&mut *tx).await?;
        tx.commit().await?;
        let _ = app.emit("speaker-labels-changed", &meeting_id);
        Ok::<_, anyhow::Error>(())
    }.await.map_err(safe_error)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn voice(i: usize) -> Vec<f32> {
        let mut v = vec![0.; model::DIM];
        v[i] = 1.;
        v
    }

    #[test]
    fn duplicate_enrollment_does_not_add_a_tied_profile() {
        let mut store = Store::empty();
        store
            .enroll("Alex".into(), voice(0), "sample-1".into())
            .unwrap();
        assert!(store
            .enroll("Other name".into(), voice(0), "sample-2".into())
            .is_err());
        assert!(store
            .enroll("Alex".into(), voice(1), "sample-1".into())
            .is_err());
        assert_eq!(store.profiles.len(), 1);
        store
            .enroll("Alex".into(), voice(1), "sample-2".into())
            .unwrap();
        assert_eq!(store.profiles.len(), 2);
        let second = rank(&voice(1), &store).unwrap().0.to_owned();
        store.profiles.remove(&second);
        assert!(rank(&voice(0), &store).is_some());
        assert!(rank(&voice(1), &store).is_none());
    }

    #[test]
    fn consent_binds_meeting_displayed_name_group_and_analysis() {
        let file = tempfile::NamedTempFile::new().unwrap();
        std::fs::write(file.path(), b"test only").unwrap();
        let turns = vec![
            Turn {
                start: 0,
                end: 64000,
                speaker: "a".into(),
            },
            Turn {
                start: 64000,
                end: 128000,
                speaker: "b".into(),
            },
        ];
        let mut a = stabilize(identify_file(file.path()).unwrap(), &turns, None);
        a.names.insert("speaker-1".into(), "Alice".into());
        a.names.insert("speaker-2".into(), "Alice".into());
        let shown = display_names(&a.visible_names());
        let name = &shown["speaker-1"];
        let token = enrollment_tokens("meeting", &a)
            .unwrap()
            .remove("speaker-1")
            .unwrap();
        assert_eq!(
            consented_name("meeting", &a, "speaker-1", name, &token).unwrap(),
            "Alice"
        );
        assert!(consented_name("other", &a, "speaker-1", name, &token).is_err());
        assert!(consented_name("meeting", &a, "speaker-2", &shown["speaker-2"], &token).is_err());
        a.names.insert("speaker-1".into(), "Bob".into());
        assert!(consented_name("meeting", &a, "speaker-1", "Bob", &token).is_err());
        a.names.insert("speaker-1".into(), "Alice".into());
        a.voice_consent_revision = Some(uuid::Uuid::new_v4());
        assert!(consented_name("meeting", &a, "speaker-1", name, &token).is_err());
        let token = enrollment_tokens("meeting", &a)
            .unwrap()
            .remove("speaker-1")
            .unwrap();
        let a = stabilize(identify_file(file.path()).unwrap(), &turns, Some(a));
        assert!(consented_name("meeting", &a, "speaker-1", name, &token).is_err());
    }

    #[test]
    fn suggestions_need_consensus_and_resolve_duplicate_claims() {
        let mut store = Store::empty();
        store.profiles.insert(
            "a".into(),
            Profile {
                name: "Same".into(),
                voice: voice(0),
                enrollment_scope: None,
            },
        );
        store.profiles.insert(
            "b".into(),
            Profile {
                name: "Same".into(),
                voice: voice(1),
                enrollment_scope: None,
            },
        );
        let mut e = Evidence::new();
        e.insert(
            "group".into(),
            vec![(voice(0), (0, 1)), (voice(0), (2, 3)), (voice(1), (4, 5))],
        );
        assert_eq!(proposals(&e, &store)[0].1, "a");
        e.insert("too-short".into(), vec![(voice(1), (0, 1))]);
        e.insert("competing".into(), vec![(voice(0), (0, 1)); 3]);
        e.insert("unknown".into(), vec![(voice(2), (0, 1)); 3]);
        assert!(proposals(&e, &store).is_empty());
    }

    #[test]
    fn changed_group_cannot_inherit_confirmed_name() {
        let mut names = BTreeMap::from([
            ("speaker-1".into(), "Saved".into()),
            ("speaker-2".into(), "Manual".into()),
        ]);
        let mut reviews = BTreeMap::from([(
            "speaker-1".into(),
            Review {
                turns: vec![(0, 100)],
                name: Some("Saved".into()),
            },
        )]);
        let turns = vec![Turn {
            speaker: "speaker-1".into(),
            start: 0,
            end: 100,
        }];
        retain_review_scope(&mut names, &mut reviews, &turns);
        assert_eq!(names["speaker-1"], "Saved");
        retain_review_scope(&mut names, &mut reviews, &[]);
        assert_eq!(names["speaker-1"], "Speaker 1");
        assert_eq!(names["speaker-2"], "Manual");
        assert!(reviews.is_empty());
    }

    #[test]
    fn wrong_dimensions_and_corrupt_voice_vectors_fail_closed() {
        let mut store = Store::empty();
        store.profiles.insert(
            "bad".into(),
            Profile {
                name: "Example".into(),
                voice: vec![f32::NAN; model::DIM],
                enrollment_scope: None,
            },
        );
        assert!(store.validate().is_err());
        store.profiles.get_mut("bad").unwrap().voice = vec![1.];
        assert!(store.validate().is_err());
    }
}
