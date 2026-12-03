use std::{path::Path, time::Duration};

use anyhow::{ensure, Context, Result};
use ring::digest::{Context as Hash, SHA256};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio_util::sync::CancellationToken;

pub(super) const PACK: &str = "speakrs-0.8.1-cpu-67f963b6";
const MODEL_URL: &str = "https://huggingface.co/avencera/speakrs-models/resolve/67f963b6a1d94fcd4678948237b3cc8bd69bf1d8";
const ARCHIVE_URL: &str = "https://github.com/avencera/speakrs/releases/download/v0.8.1/speakrs-v0.8.1-aarch64-apple-darwin.tar.gz";
type Pin = (&'static str, u64, &'static str);
const ARCHIVE: Pin = ("helper.tar.gz", 3088305, "1f0a81d4a122eb019efb15c02e6f94ab5f71f5b6819909dd1cdd2f0374898eef");
const HELPER: Pin = ("speakrs", 6777184, "fbf2e8fb0498b1ceafcb042da9b04a45d3ba64f2a7a17dbeef538b61c1c50bc7");
const MODELS: &[Pin] = &[
    ("plda_lda.npy", 131200, "e20c9b012bebd1aabda5a38a127e63a43cf35debdc502715fc143e2fb6bc3c4b"),
    ("plda_mean1.npy", 2176, "e424c0c352182aa8e0f555dec1f3b30e29a20b9ed6b25d339f112af92e51e36f"),
    ("plda_mean2.npy", 640, "6f6fb708a2037197b5b84ffeaa8f140cb878088fbecd6ab042ad26a7691bd2cf"),
    ("plda_mu.npy", 1152, "d286d48acf99bbc1ed1502fed0a3e361ae5626ce1870c8be9f7397c5e47886c6"),
    ("plda_psi.npy", 1152, "d7128c9ed2f28a9781971805131129f077c04f948e2df12e52dcdb99f2b4e5f5"),
    ("plda_tr.npy", 131200, "e700b68cb319de3fafb5fa093eb9222c23c447084741f8d3a533640d425510ee"),
    ("segmentation-3.0.safetensors", 5897576, "88e7883cf56f679170e162419efddf970f929915281ebce80e351c42b5a7115d"),
    ("wespeaker-multimask-tail.safetensors", 26527656, "b97b090ceebcf10924732ad4552a2d867d76d38dcc1409a13687a6ba71ff1ef3"),
    ("wespeaker-voxceleb-resnet34.min_num_samples.txt", 4, "e4df891c484d7abb985dadf539fa1883a646dab6337af5cae4159c587b7050cc"),
];

pub(super) fn looks_installed(dir: &Path) -> bool {
    std::iter::once(&HELPER).chain(MODELS).all(|(name, size, _)| {
        std::fs::symlink_metadata(dir.join(name))
            .is_ok_and(|m| m.is_file() && m.len() == *size)
    })
}

#[cfg(test)]
pub(super) fn write_size_only_fixture(dir: &Path) {
    std::fs::create_dir_all(dir).unwrap();
    for &(name, size, _) in std::iter::once(&HELPER).chain(MODELS) {
        std::fs::File::create(dir.join(name)).unwrap().set_len(size).unwrap();
    }
}

fn matches_hash(hash: Hash, expected: &str) -> bool {
    hash.finish().as_ref().iter().map(|b| format!("{b:02x}")).collect::<String>() == expected
}

async fn verify(dir: &Path, (name, size, sha): Pin) -> Result<()> {
    let path = dir.join(name);
    let meta = tokio::fs::symlink_metadata(&path).await?;
    ensure!(meta.is_file() && meta.len() == size, "Invalid local speaker asset: {name}");
    let mut file = tokio::fs::File::open(path).await?.take(size + 1);
    let mut hash = Hash::new(&SHA256);
    let mut buf = vec![0; 64 * 1024];
    loop {
        let n = file.read(&mut buf).await?;
        if n == 0 { break; }
        hash.update(&buf[..n]);
    }
    ensure!(matches_hash(hash, sha), "Speaker asset checksum mismatch: {name}");
    Ok(())
}

pub(super) async fn prepare(
    dir: &Path,
    allow_download: bool,
    cancel: &CancellationToken,
    mut progress: impl FnMut(u64, u64),
) -> Result<()> {
    tokio::select! {
        biased;
        _ = cancel.cancelled() => anyhow::bail!("Speaker analysis cancelled"),
        result = async {
            if verify_pack(dir).await.is_ok() { return Ok(()); }
            ensure!(allow_download, "The local speaker download is missing or damaged. Use Identify speakers to set it up again.");
            install(dir, &mut progress).await
        } => result,
    }
}

async fn verify_pack(dir: &Path) -> Result<()> {
    for &pin in std::iter::once(&HELPER).chain(MODELS) { verify(dir, pin).await?; }
    Ok(())
}

async fn install(dir: &Path, progress: &mut impl FnMut(u64, u64)) -> Result<()> {
    let parent = dir.parent().context("Speaker cache path unavailable")?;
    tokio::fs::create_dir_all(parent).await?;
    let staged = tempfile::tempdir_in(parent)?;
    let client = reqwest::Client::builder().timeout(Duration::from_secs(180)).build()?;
    let total = ARCHIVE.1 + MODELS.iter().map(|pin| pin.1).sum::<u64>();
    let mut completed = 0;
    for &pin in std::iter::once(&ARCHIVE).chain(MODELS) {
        let url = if pin.0 == ARCHIVE.0 { ARCHIVE_URL.to_owned() } else { format!("{MODEL_URL}/{}", pin.0) };
        let mut response = client.get(url).send().await?.error_for_status()?;
        let mut output = tokio::fs::File::create(staged.path().join(pin.0)).await?;
        let mut count = 0;
        let mut hash = Hash::new(&SHA256);
        progress(completed, total);
        while let Some(chunk) = response.chunk().await? {
            count += chunk.len() as u64;
            ensure!(count <= pin.1, "Speaker download exceeded expected size: {}", pin.0);
            hash.update(&chunk);
            output.write_all(&chunk).await?;
            progress(completed + count, total);
        }
        output.flush().await?;
        ensure!(count == pin.1 && matches_hash(hash, pin.2), "Speaker download verification failed: {}", pin.0);
        completed += count;
    }
    // Extract just the named member of the already verified archive, never archive paths.
    let unpack = tokio::process::Command::new("/usr/bin/tar")
        .arg("-xOzf").arg(staged.path().join(ARCHIVE.0)).arg(HELPER.0)
        .kill_on_drop(true).output().await?;
    ensure!(unpack.status.success() && unpack.stdout.len() as u64 == HELPER.1, "Could not unpack speaker helper");
    let executable = staged.path().join(HELPER.0);
    tokio::fs::write(&executable, unpack.stdout).await?;
    verify(staged.path(), HELPER).await?;
    tokio::fs::set_permissions(&executable, std::os::unix::fs::PermissionsExt::from_mode(0o700)).await?;
    tokio::fs::remove_file(staged.path().join(ARCHIVE.0)).await?;
    // Only a fully verified pack is published; installation is serialized with analysis.
    if dir.exists() { std::fs::remove_dir_all(dir)?; }
    std::fs::rename(staged.path(), dir)?;
    Ok(())
}
