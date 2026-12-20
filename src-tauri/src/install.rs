//! Turns downloaded files into an installed game:
//! - ROMs are placed in `<rom_dir>/<platform>/` (extracting zips/7z when needed)
//! - archives (zip/7z/tar/rar, incl. multi-part) are extracted
//! - setup executables run silently (Inno Setup / NSIS / MSI detected automatically)
//! - DirectX / VC++ redistributables shipped with the game are installed (Windows)
//! - the game executable is detected for launching and Steam import

use std::{
    fs,
    io::{Read, Write},
    path::{Path, PathBuf},
    process::Command,
};

use anyhow::{bail, Context, Result};
use serde::{Deserialize, Serialize};
use walkdir::WalkDir;

use crate::config::Settings;
use crate::sources::{platform_from_ext, CatalogEntry, InstallKind};

#[derive(Clone, Serialize, Deserialize, Debug)]
pub struct Installed {
    pub install_dir: PathBuf,
    /// Game exe for PC, ROM file for emulated platforms.
    pub target: Option<PathBuf>,
    pub args: Option<String>,
    pub is_rom: bool,
}

const ARCHIVES: &[&str] = &["zip", "7z", "rar", "tar", "gz", "tgz", "xz", "txz", "bz2", "001"];

fn ext(p: &Path) -> String {
    p.extension().map(|e| e.to_string_lossy().to_lowercase()).unwrap_or_default()
}

fn is_archive(p: &Path) -> bool {
    let n = p.file_name().map(|n| n.to_string_lossy().to_lowercase()).unwrap_or_default();
    ARCHIVES.contains(&ext(p).as_str()) || n.ends_with(".tar.gz") || n.ends_with(".tar.xz")
}

/// Only the first volume of a multi-part archive should be opened.
fn is_first_volume(p: &Path) -> bool {
    let n = p.file_name().map(|n| n.to_string_lossy().to_lowercase()).unwrap_or_default();
    let re_part = regex::Regex::new(r"\.part(\d+)\.rar$").unwrap();
    if let Some(c) = re_part.captures(&n) {
        return c[1].parse::<u32>().unwrap_or(0) == 1;
    }
    if regex::Regex::new(r"\.(\d{3})$").unwrap().is_match(&n) {
        return n.ends_with(".001");
    }
    !regex::Regex::new(r"\.r\d{2}$").unwrap().is_match(&n)
}

pub fn safe_dir_name(s: &str) -> String {
    let cleaned: String = s.chars().map(|c| if r#"<>:"/\|?*"#.contains(c) || c.is_control() { '_' } else { c }).collect();
    let t = cleaned.trim().trim_end_matches('.').to_string();
    if t.is_empty() { "Game".into() } else { t }
}

// ------------------------------------------------------------------ progress reporting

/// Install progress: `line` adds a permanent entry to the job's log, `status` only
/// updates the live status text (for ticking progress like percentages and timers).
pub struct Reporter<'a> {
    f: &'a mut dyn FnMut(bool, &str),
    last_status: std::time::Instant,
}

impl<'a> Reporter<'a> {
    pub fn new(f: &'a mut dyn FnMut(bool, &str)) -> Self {
        Self { f, last_status: std::time::Instant::now() - std::time::Duration::from_secs(5) }
    }
    pub fn line(&mut self, m: &str) {
        tracing::info!("install: {m}");
        (self.f)(true, m);
    }
    /// Throttled to about one update a second.
    pub fn status(&mut self, m: &str) {
        if self.last_status.elapsed() >= std::time::Duration::from_millis(900) {
            self.last_status = std::time::Instant::now();
            (self.f)(false, m);
        }
    }
}

fn fmt_bytes(n: u64) -> String {
    let u = ["B", "KB", "MB", "GB", "TB"];
    let mut v = n as f64;
    let mut i = 0;
    while v >= 1024.0 && i < u.len() - 1 {
        v /= 1024.0;
        i += 1;
    }
    if i == 0 { format!("{n} B") } else { format!("{v:.1} {}", u[i]) }
}

pub fn fmt_bytes_pub(n: u64) -> String {
    fmt_bytes(n)
}

fn fmt_elapsed(d: std::time::Duration) -> String {
    let s = d.as_secs();
    if s < 60 { format!("{s}s") } else { format!("{}m {:02}s", s / 60, s % 60) }
}

// ------------------------------------------------------------------ payload check

/// What a downloaded file actually is, from its first bytes.
fn sniff(head: &[u8]) -> &'static str {
    let mut h = head;
    if h.starts_with(&[0xEF, 0xBB, 0xBF]) {
        h = &h[3..];
    }
    let lower: String = String::from_utf8_lossy(&h[..h.len().min(512)]).trim_start().chars().take(200).collect::<String>().to_lowercase();
    if lower.starts_with("<!doctype html") || lower.starts_with("<html") || lower.starts_with("<head") || lower.starts_with("<!--") || lower.starts_with("<meta") || lower.starts_with("<script") {
        return "html";
    }
    if h.starts_with(b"Rar!\x1a\x07") {
        "rar"
    } else if h.starts_with(&[b'7', b'z', 0xBC, 0xAF, 0x27, 0x1C]) {
        "7z"
    } else if h.starts_with(b"PK") {
        "zip"
    } else if h.starts_with(&[0x1f, 0x8b]) {
        "gz"
    } else if h.starts_with(b"MZ") {
        "exe"
    } else if h.starts_with(&[0xD0, 0xCF, 0x11, 0xE0]) {
        "msi"
    } else if lower.starts_with('{') || lower.starts_with('[') {
        "json"
    } else {
        "other"
    }
}

/// Fails (and deletes the file) when a download is a web page instead of the
/// file, or an archive's first bytes don't match its extension.
pub fn check_payload(path: &Path, url: &str) -> Result<()> {
    let mut head = vec![0u8; 4096];
    let n = fs::File::open(path).and_then(|mut f| f.read(&mut head)).unwrap_or(0);
    head.truncate(n);
    let name = path.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_default();
    let lname = name.to_lowercase();
    let e = ext(path);
    let kind = sniff(&head);
    let expects_binary = !matches!(e.as_str(), "html" | "htm" | "txt" | "json" | "xml" | "nfo" | "md" | "cue" | "m3u" | "gdi");
    let host = url::Url::parse(url).ok().and_then(|u| u.host_str().map(String::from)).unwrap_or_else(|| "the site".into());

    if kind == "html" && expects_binary {
        let _ = fs::remove_file(path);
        bail!(
            "{name} is a web page, not the file: {host} showed a download page instead of sending the file itself. \
             Pick a debrid service under \"Download via\" on the game page (or Retry via one in Downloads) so it can unlock the link."
        );
    }
    // Extension says archive but bytes disagree -> truncated or wrong file. Every RAR volume
    // (.rar, .partNN.rar) starts with the RAR signature; later 7z volumes (.7z.002) are a plain
    // byte split with no header, so only the first of those is checked.
    let mismatch = match e.as_str() {
        "rar" => kind != "rar",
        "7z" => kind != "7z",
        "zip" => kind != "zip",
        "001" if lname.contains(".7z.") => kind != "7z",
        _ => false,
    };
    if mismatch && !head.is_empty() {
        let _ = fs::remove_file(path);
        bail!("{name} from {host} isn't a valid {} archive (it looks like {kind}); it may be incomplete or the wrong file. It was deleted so Retry downloads it again.", e.to_uppercase());
    }
    if head.is_empty() {
        let _ = fs::remove_file(path);
        bail!("{name} from {host} downloaded as an empty file. It was deleted so Retry downloads it again.");
    }
    Ok(())
}

// ------------------------------------------------------------------ extraction

pub fn extract(archive: &Path, dest: &Path, low_memory: bool, rep: &mut Reporter) -> Result<()> {
    fs::create_dir_all(dest)?;
    let n = archive.file_name().map(|n| n.to_string_lossy().to_lowercase()).unwrap_or_default();
    let started = std::time::Instant::now();
    let r = match ext(archive).as_str() {
        "zip" => extract_zip(archive, dest, rep),
        "7z" => extract_7z(archive, dest, rep),
        "rar" => extract_rar(archive, dest, rep),
        "001" if n.contains(".7z.") => {
            // Split 7z volumes are a plain byte split: join and extract.
            rep.line("Joining split 7z volumes");
            let joined = dest.join(".loadout-joined.7z");
            join_volumes(archive, &joined)?;
            let r = extract_7z(&joined, dest, rep);
            let _ = fs::remove_file(&joined);
            r
        }
        "001" if n.contains(".zip.") => {
            rep.line("Joining split zip volumes");
            let joined = dest.join(".loadout-joined.zip");
            join_volumes(archive, &joined)?;
            let r = extract_zip(&joined, dest, rep);
            let _ = fs::remove_file(&joined);
            r
        }
        "tar" => extract_tar(tar::Archive::new(fs::File::open(archive)?), dest, rep),
        "gz" | "tgz" => extract_tar(tar::Archive::new(flate2::read::GzDecoder::new(fs::File::open(archive)?)), dest, rep),
        "xz" | "txz" => extract_tar(tar::Archive::new(xz2::read::XzDecoder::new(fs::File::open(archive)?)), dest, rep),
        _ => extract_external(archive, dest, low_memory, rep),
    };
    r.with_context(|| format!("extracting {}", archive.display()))?;
    rep.line(&format!("Extracted {} in {}", archive.file_name().unwrap_or_default().to_string_lossy(), fmt_elapsed(started.elapsed())));
    Ok(())
}

fn extract_7z(archive: &Path, dest: &Path, rep: &mut Reporter) -> Result<()> {
    let mut files = 0u64;
    let mut bytes = 0u64;
    let packed = fs::metadata(archive).map(|m| m.len()).unwrap_or(0);
    sevenz_rust2::decompress_file_with_extract_fn(archive, dest, |entry, reader, path| {
        let r = sevenz_rust2::default_entry_extract_fn(entry, reader, path);
        if !entry.is_directory() {
            files += 1;
            bytes += entry.size();
            rep.status(&format!("Extracting {}: {files} files, {} written ({} archive)", entry.name(), fmt_bytes(bytes), fmt_bytes(packed)));
        }
        r
    })
    .map_err(|e| anyhow::anyhow!("{e}"))?;
    rep.line(&format!("7z: {files} files, {} unpacked", fmt_bytes(bytes)));
    Ok(())
}

fn extract_tar<R: Read>(mut a: tar::Archive<R>, dest: &Path, rep: &mut Reporter) -> Result<()> {
    let mut files = 0u64;
    let mut bytes = 0u64;
    for e in a.entries()? {
        let mut e = e?;
        bytes += e.size();
        files += 1;
        let name = e.path().map(|p| p.to_string_lossy().to_string()).unwrap_or_default();
        e.unpack_in(dest)?;
        rep.status(&format!("Extracting {name}: {files} files, {}", fmt_bytes(bytes)));
    }
    rep.line(&format!("tar: {files} files, {} unpacked", fmt_bytes(bytes)));
    Ok(())
}

fn join_volumes(first: &Path, out: &Path) -> Result<()> {
    let base = first.to_string_lossy();
    let stem = &base[..base.len() - 3];
    let mut w = fs::File::create(out)?;
    for i in 1..1000 {
        let p = PathBuf::from(format!("{stem}{i:03}"));
        if !p.exists() {
            break;
        }
        std::io::copy(&mut fs::File::open(&p)?, &mut w)?;
    }
    Ok(())
}

fn extract_zip(archive: &Path, dest: &Path, rep: &mut Reporter) -> Result<()> {
    let mut z = zip::ZipArchive::new(fs::File::open(archive)?).context("not a valid zip")?;
    let count = z.len();
    let total: u64 = (0..count).filter_map(|i| z.by_index_raw(i).ok().map(|f| f.size())).sum();
    rep.line(&format!("zip: {count} entries, {} to unpack", fmt_bytes(total)));
    let mut done = 0u64;
    for i in 0..count {
        let mut f = z.by_index(i)?;
        done += f.size();
        let pct = if total > 0 { done * 100 / total } else { 0 };
        rep.status(&format!("Extracting {}: {}/{count} files, {} / {} ({pct}%)", f.name(), i + 1, fmt_bytes(done), fmt_bytes(total)));
        let Some(rel) = f.enclosed_name() else { continue }; // blocks ../ path traversal
        let out = dest.join(rel);
        if f.is_dir() {
            fs::create_dir_all(&out)?;
            continue;
        }
        if let Some(p) = out.parent() {
            fs::create_dir_all(p)?;
        }
        let mut w = fs::File::create(&out)?;
        let mut buf = vec![0u8; 1 << 20];
        loop {
            let n = f.read(&mut buf)?;
            if n == 0 {
                break;
            }
            w.write_all(&buf[..n])?;
        }
    }
    Ok(())
}

/// All volumes of the multi-part set `first` belongs to (`name.partNN.rar`), in order.
/// A single `.rar` returns just itself.
fn rar_volumes(first: &Path) -> Result<Vec<PathBuf>> {
    let name = first.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_default();
    let re = regex::Regex::new(r"(?i)^(.*)\.part(\d+)\.rar$").unwrap();
    let Some(c) = re.captures(&name) else {
        return Ok(vec![first.to_path_buf()]);
    };
    let base = c[1].to_lowercase();
    let dir = first.parent().unwrap_or(Path::new("."));
    let mut parts: Vec<(u32, PathBuf)> = fs::read_dir(dir)?
        .flatten()
        .filter_map(|e| {
            let n = e.file_name().to_string_lossy().to_string();
            let c = re.captures(&n)?;
            (c[1].to_lowercase() == base).then(|| (c[2].parse().unwrap_or(0), e.path()))
        })
        .collect();
    parts.sort();
    Ok(parts.into_iter().map(|(_, p)| p).collect())
}

/// Check a RAR set before unpacking so the error names the actual problem
/// (a missing part, or a part that is really a web page / cut-off download).
fn check_rar_set(first: &Path) -> Result<Vec<PathBuf>> {
    let vols = rar_volumes(first)?;
    let re = regex::Regex::new(r"(?i)\.part(\d+)\.rar$").unwrap();
    let nums: Vec<u32> = vols
        .iter()
        .filter_map(|p| re.captures(&p.file_name()?.to_string_lossy()).and_then(|c| c[1].parse().ok()))
        .collect();
    if let Some(&last) = nums.last() {
        let missing: Vec<String> = (1..=last).filter(|n| !nums.contains(n)).map(|n| format!("part {n}")).collect();
        if !missing.is_empty() {
            bail!("the download is incomplete: {} of this multi-part archive is missing. Retry the download.", missing.join(", "));
        }
    }
    for v in &vols {
        let mut head = [0u8; 8];
        let n = fs::File::open(v).and_then(|mut f| f.read(&mut head)).unwrap_or(0);
        if sniff(&head[..n]) != "rar" {
            bail!(
                "{} isn't a RAR file (it looks like {}): that part didn't download correctly. Delete it and retry the download.",
                v.file_name().unwrap_or_default().to_string_lossy(),
                if n == 0 { "an empty file" } else { sniff(&head[..n]) }
            );
        }
    }
    Ok(vols)
}

/// RAR (single or multi-part, RAR4 and RAR5) with the built-in UnRAR library, the same
/// way Fit-Launcher does it: open the first part and let the library walk the volumes.
/// Nothing needs to be installed, and inside a Flatpak nothing runs on the host.
fn extract_rar(archive: &Path, dest: &Path, rep: &mut Reporter) -> Result<()> {
    let vols = check_rar_set(archive)?;
    let packed: u64 = vols.iter().filter_map(|v| fs::metadata(v).ok()).map(|m| m.len()).sum();
    if vols.len() > 1 {
        rep.line(&format!("RAR set: {} parts, {}", vols.len(), fmt_bytes(packed)));
    }
    use unrar_ng_sys as rar;
    // UnRAR converts file names with the C library's locale; without a UTF-8 one,
    // non-English file names come out garbled on Linux.
    #[cfg(unix)]
    {
        static LOCALE: std::sync::Once = std::sync::Once::new();
        LOCALE.call_once(|| unsafe {
            for l in [c"C.UTF-8", c"en_US.UTF-8", c""] {
                if !libc::setlocale(libc::LC_CTYPE, l.as_ptr()).is_null() {
                    break;
                }
            }
        });
    }
    let explain = |code: i32, what: &str| -> anyhow::Error {
        match code {
            rar::ERAR_MISSING_PASSWORD | rar::ERAR_BAD_PASSWORD => anyhow::anyhow!("this archive is password-protected, which Loadout can't unpack automatically"),
            rar::ERAR_BAD_DATA | rar::ERAR_BAD_ARCHIVE | rar::ERAR_UNKNOWN_FORMAT => {
                anyhow::anyhow!("the archive is damaged while {what}: a part didn't download completely. Retry the download.")
            }
            rar::ERAR_EOPEN => anyhow::anyhow!("a part of the archive couldn't be opened while {what}: it may be missing, cut off, or still in use"),
            rar::ERAR_ECREATE | rar::ERAR_EWRITE => anyhow::anyhow!("couldn't write the unpacked files while {what}: check free disk space and folder permissions"),
            rar::ERAR_NO_MEMORY => anyhow::anyhow!("not enough memory to unpack this archive"),
            c => anyhow::anyhow!("UnRAR error {c} while {what}"),
        }
    };

    let wide = |p: &Path| widestring::WideCString::from_os_str(p.as_os_str()).map_err(|_| anyhow::anyhow!("path contains a NUL character: {}", p.display()));
    let wdest = wide(dest)?;
    #[cfg(any(target_os = "linux", target_os = "netbsd"))]
    let name = std::ffi::CString::new(archive.to_string_lossy().as_bytes())?;
    #[cfg(not(any(target_os = "linux", target_os = "netbsd")))]
    let name = wide(archive)?;

    struct Close(*const rar::Handle);
    impl Drop for Close {
        fn drop(&mut self) {
            unsafe { rar::RARCloseArchive(self.0) };
        }
    }

    // No callback is registered: the library then opens each next volume itself and
    // reports a missing one as ERAR_EOPEN.
    let data = rar::OpenArchiveDataEx::new(name.as_ptr() as *const _, rar::RAR_OM_EXTRACT);
    let handle = unsafe { rar::RAROpenArchiveEx(&data) };
    if handle.is_null() || data.open_result != 0 {
        return Err(explain(data.open_result as i32, "opening it"));
    }
    let _close = Close(handle);

    let (mut files, mut bytes) = (0u64, 0u64);
    loop {
        let header = Box::new(rar::HeaderDataEx::default());
        match unsafe { rar::RARReadHeaderEx(handle, &*header) } {
            rar::ERAR_SUCCESS => {}
            rar::ERAR_END_ARCHIVE => break,
            c => return Err(explain(c, "reading its file list")),
        }
        // The header struct is packed: copy fields out before borrowing them.
        let fw = header.filename_w;
        let (flags, size_lo, size_hi) = (header.flags, header.unp_size, header.unp_size_high);
        let end = fw.iter().position(|&c| c == 0).unwrap_or(fw.len());
        let fname = widestring::WideStr::from_slice(unsafe { std::slice::from_raw_parts(fw.as_ptr() as *const widestring::WideChar, end) }).to_string_lossy();
        const RHDF_DIRECTORY: u32 = 0x20;
        if flags & RHDF_DIRECTORY == 0 {
            files += 1;
            bytes += ((size_hi as u64) << 32) | size_lo as u64;
            rep.status(&format!("Extracting {fname}: {files} files, {} written ({} archive)", fmt_bytes(bytes), fmt_bytes(packed)));
        }
        let rc = unsafe { rar::RARProcessFileW(handle, rar::RAR_EXTRACT, wdest.as_ptr() as *const _, std::ptr::null()) };
        if rc != rar::ERAR_SUCCESS {
            return Err(explain(rc, &format!("unpacking {fname}")));
        }
    }
    rep.line(&format!("RAR: {files} files, {} unpacked", fmt_bytes(bytes)));
    Ok(())
}

/// Other archive types (.bz2, old-style .001 RAR splits...): use 7-Zip or unrar if installed.
fn extract_external(archive: &Path, dest: &Path, low_memory: bool, rep: &mut Reporter) -> Result<()> {
    let mut candidates: Vec<PathBuf> = vec![];
    if cfg!(windows) {
        for base in [std::env::var("ProgramFiles").ok(), std::env::var("ProgramFiles(x86)").ok()].into_iter().flatten() {
            candidates.push(PathBuf::from(&base).join("7-Zip").join("7z.exe"));
            candidates.push(PathBuf::from(&base).join("WinRAR").join("UnRAR.exe"));
        }
    }
    let found = candidates.into_iter().find(|p| p.exists()).or_else(|| {
        // PATH lookup (inside a Flatpak this asks the host system)
        ["7z", "7zz", "7za", "unrar"].iter().find_map(|n| crate::sandbox::host_which(n))
    });
    let tool = found.context(
        "This archive type needs 7-Zip or UnRAR installed (https://www.7-zip.org; on Linux the p7zip or unrar package). Install it and retry the install from the Downloads page.",
    )?;
    let name = tool.file_name().unwrap().to_string_lossy().to_lowercase();
    let mut cmd = if cfg!(windows) { Command::new(&tool) } else { crate::sandbox::host(&tool) };
    if name.contains("unrar") {
        cmd.arg("x").arg("-o+").arg("-y").arg(archive).arg(format!("{}{}", dest.display(), std::path::MAIN_SEPARATOR));
    } else {
        // -bsp1: progress to stdout, -bb1: list files as they're extracted
        cmd.arg("x").arg("-y").arg("-bsp1").arg("-bb1").arg(format!("-o{}", dest.display())).arg(archive);
        if low_memory {
            cmd.arg("-mmt=1");
        }
    }
    no_window(&mut cmd);
    rep.line(&format!("Using {} for {}", tool.display(), archive.file_name().unwrap_or_default().to_string_lossy()));
    cmd.stdout(std::process::Stdio::piped()).stderr(std::process::Stdio::piped());
    let mut child = cmd.spawn().with_context(|| format!("running {}", tool.display()))?;
    let mut stderr = child.stderr.take();
    let err_thread = std::thread::spawn(move || {
        let mut s = String::new();
        if let Some(e) = stderr.as_mut() {
            let _ = e.read_to_string(&mut s);
        }
        s
    });
    // 7-Zip/UnRAR redraw their progress with \r and backspaces; split on those too.
    let pct_re = regex::Regex::new(r"(\d{1,3})%").unwrap();
    let mut last_file = String::new();
    let mut tail: Vec<String> = vec![];
    if let Some(mut out) = child.stdout.take() {
        let mut buf = [0u8; 8192];
        let mut acc = String::new();
        loop {
            let n = out.read(&mut buf).unwrap_or(0);
            if n == 0 {
                break;
            }
            acc.push_str(&String::from_utf8_lossy(&buf[..n]));
            while let Some(pos) = acc.find(|c| c == '\n' || c == '\r' || c == '\u{8}') {
                let piece: String = acc.drain(..=pos).collect();
                let piece = piece.trim_matches(|c: char| c.is_whitespace() || c == '\u{8}').to_string();
                if piece.is_empty() {
                    continue;
                }
                if let Some(f) = piece.strip_prefix("- ").or_else(|| piece.strip_prefix("Extracting  ")) {
                    last_file = f.trim().to_string();
                }
                if let Some(c) = pct_re.captures_iter(&piece).last() {
                    rep.status(&format!("Extracting {}%: {last_file}", &c[1]));
                }
                tail.push(piece);
                if tail.len() > 12 {
                    tail.remove(0);
                }
            }
        }
    }
    let status = child.wait()?;
    let err = err_thread.join().unwrap_or_default();
    if !status.success() {
        let detail = if err.trim().is_empty() { tail.join(" | ") } else { err.trim().to_string() };
        bail!("{} failed ({status}): {detail}", tool.display());
    }
    Ok(())
}

fn no_window(_cmd: &mut Command) {
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        _cmd.creation_flags(0x08000000);
    }
}

/// If extraction produced a single top-level folder, flatten it.
fn flatten_single_dir(dir: &Path) -> Result<()> {
    let entries: Vec<_> = fs::read_dir(dir)?.filter_map(|e| e.ok()).collect();
    if entries.len() == 1 && entries[0].path().is_dir() {
        let inner = entries[0].path();
        let tmp = dir.join(".loadout-flatten");
        fs::rename(&inner, &tmp)?;
        for e in fs::read_dir(&tmp)? {
            let e = e?;
            fs::rename(e.path(), dir.join(e.file_name()))?;
        }
        fs::remove_dir(&tmp)?;
    }
    Ok(())
}

// ------------------------------------------------------------------ installers

#[derive(Debug, PartialEq)]
enum SetupKind {
    Inno,
    Nsis,
    Msi,
    Unknown,
}

fn detect_setup(p: &Path) -> SetupKind {
    if ext(p) == "msi" {
        return SetupKind::Msi;
    }
    let mut buf = vec![0u8; 4 * 1024 * 1024];
    let n = fs::File::open(p).and_then(|mut f| f.read(&mut buf)).unwrap_or(0);
    let hay = &buf[..n];
    let has = |needle: &[u8]| hay.windows(needle.len()).any(|w| w == needle);
    if has(b"Inno Setup") {
        SetupKind::Inno
    } else if has(b"Nullsoft") || has(b"NSIS") {
        SetupKind::Nsis
    } else {
        SetupKind::Unknown
    }
}

fn find_setup(dir: &Path, hint: Option<&str>) -> Option<PathBuf> {
    if let Some(h) = hint {
        let p = dir.join(h);
        if p.exists() {
            return Some(p);
        }
    }
    let mut best: Option<PathBuf> = None;
    for e in WalkDir::new(dir).max_depth(2).into_iter().filter_map(|e| e.ok()) {
        let n = e.file_name().to_string_lossy().to_lowercase();
        if (n.starts_with("setup") || n.starts_with("install")) && (n.ends_with(".exe") || n.ends_with(".msi")) {
            if best.as_ref().map(|b| e.depth() < b.components().count()).unwrap_or(true) {
                best = Some(e.path().to_path_buf());
            }
        }
    }
    best
}

fn run_setup(setup: &Path, target: &Path, s: &Settings, extra: Option<&str>, rep: &mut Reporter) -> Result<()> {
    fs::create_dir_all(target)?;
    let kind = detect_setup(setup);
    let tdir = target.to_string_lossy().to_string();
    let user_args: Vec<String> = extra
        .map(String::from)
        .or_else(|| Some(s.install.installer_args.clone()).filter(|a| !a.trim().is_empty()))
        .map(|a| split_args(&a))
        .unwrap_or_default();
    let (prog, mut args): (PathBuf, Vec<String>) = match kind {
        SetupKind::Msi => (PathBuf::from("msiexec"), vec!["/i".into(), setup.to_string_lossy().into(), "/qn".into(), "/norestart".into(), format!("INSTALLDIR={tdir}"), format!("TARGETDIR={tdir}")]),
        SetupKind::Inno => (
            setup.to_path_buf(),
            vec!["/VERYSILENT".into(), "/SUPPRESSMSGBOXES".into(), "/NORESTART".into(), "/SP-".into(), "/NOCANCEL".into(), format!("/DIR={tdir}")],
        ),
        // NSIS: /D= must be last and unquoted.
        SetupKind::Nsis => (setup.to_path_buf(), vec!["/S".into(), format!("/D={tdir}")]),
        SetupKind::Unknown => (setup.to_path_buf(), vec!["/S".into(), "/VERYSILENT".into(), "/quiet".into()]),
    };
    if !user_args.is_empty() {
        args = if kind == SetupKind::Msi { [args, user_args].concat() } else { user_args.into_iter().map(|a| a.replace("{dir}", &tdir)).collect() };
    }
    let kind_name = match kind {
        SetupKind::Inno => "Inno Setup",
        SetupKind::Nsis => "NSIS",
        SetupKind::Msi => "MSI",
        SetupKind::Unknown => "unknown installer type",
    };
    let name = setup.file_name().unwrap_or_default().to_string_lossy().to_string();
    rep.line(&format!("{name}: {kind_name}, installing to {tdir}"));
    rep.line(&format!("Arguments: {}", args.iter().map(|a| win_arg(a)).collect::<Vec<_>>().join(" ")));
    if cfg!(windows) {
        let code = run_windows_ticking(&prog, &args, &mut |el| rep.status(&format!("Running {name} silently ({kind_name})… {}", fmt_elapsed(el))))?;
        rep.line(&format!("{name} finished with exit code {code}{}", if code == 3010 { " (restart recommended)" } else { "" }));
        // 3010 = success, reboot required (msiexec / many setups)
        if code != 0 && code != 3010 {
            bail!("installer exited with code {code}");
        }
        return Ok(());
    }
    let mut cmd = {
        let runner = split_args(&s.install.windows_runner);
        let (bin, rest) = runner.split_first().context("Set a Windows runner (e.g. wine) in Settings > Install to run Windows installers on Linux")?;
        let mut c = crate::sandbox::host(bin);
        c.args(rest).arg(&prog).args(&args);
        c
    };
    let mut child = cmd.spawn().with_context(|| format!("launching {}", setup.display()))?;
    let started = std::time::Instant::now();
    let status = loop {
        if let Some(st) = child.try_wait()? {
            break st;
        }
        std::thread::sleep(std::time::Duration::from_millis(500));
        rep.status(&format!("Running {name} through {} ({kind_name})… {}", s.install.windows_runner, fmt_elapsed(started.elapsed())));
    };
    rep.line(&format!("{name} finished: {status}"));
    if !status.success() {
        bail!("installer exited with {status}");
    }
    Ok(())
}

/// Quote one argument the way Windows installers expect it:
/// NSIS `/D=` must stay unquoted (even with spaces), `KEY=value with spaces` becomes
/// `KEY="value with spaces"` (Inno `/DIR=`, msiexec properties), anything else is wrapped whole.
pub fn win_arg(a: &str) -> String {
    if a.starts_with("/D=") || !a.contains(' ') {
        return a.to_string();
    }
    if let Some((k, v)) = a.split_once('=') {
        if !k.contains(' ') {
            return format!("{k}=\"{v}\"");
        }
    }
    format!("\"{a}\"")
}

/// Run a Windows program and wait for it, returning its exit code. Programs marked
/// "requires administrator" can't be started directly (error 740), so those are
/// started again through the normal UAC prompt.
/// Like `run_windows`, calling `tick` with the elapsed time while the program runs.
pub fn run_windows_ticking(prog: &Path, args: &[String], tick: &mut dyn FnMut(std::time::Duration)) -> Result<i32> {
    let line = args.iter().map(|a| win_arg(a)).collect::<Vec<_>>().join(" ");
    run_windows_line(prog, &line, tick)
}

#[allow(dead_code)]
fn wait_child(child: &mut std::process::Child, tick: &mut dyn FnMut(std::time::Duration)) -> Result<std::process::ExitStatus> {
    let started = std::time::Instant::now();
    loop {
        if let Some(st) = child.try_wait()? {
            return Ok(st);
        }
        std::thread::sleep(std::time::Duration::from_millis(500));
        tick(started.elapsed());
    }
}

#[cfg(windows)]
fn run_windows_line(prog: &Path, line: &str, tick: &mut dyn FnMut(std::time::Duration)) -> Result<i32> {
    use std::os::windows::process::CommandExt;
    match Command::new(prog).raw_arg(line).spawn() {
        Ok(mut child) => return Ok(wait_child(&mut child, tick)?.code().unwrap_or(-1)),
        Err(e) if e.raw_os_error() == Some(740) => {
            tracing::info!("{} needs administrator rights; asking through UAC", prog.display());
        }
        Err(e) => return Err(anyhow::Error::from(e).context(format!("launching {}", prog.display()))),
    }
    let q = |s: &str| format!("'{}'", s.replace('\'', "''"));
    let start = if line.is_empty() {
        format!("Start-Process -FilePath {} -Verb RunAs -Wait -PassThru", q(&prog.to_string_lossy()))
    } else {
        format!("Start-Process -FilePath {} -ArgumentList {} -Verb RunAs -Wait -PassThru", q(&prog.to_string_lossy()), q(line))
    };
    let script = format!("try {{ $p = {start}; exit $p.ExitCode }} catch {{ Write-Error $_; exit 1223 }}");
    let mut child = Command::new("powershell")
        .args(["-NoProfile", "-ExecutionPolicy", "Bypass", "-WindowStyle", "Hidden", "-Command", script.as_str()])
        .creation_flags(0x08000000)
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .context("starting PowerShell to request administrator rights")?;
    let code = wait_child(&mut child, tick)?.code().unwrap_or(-1);
    if code == 1223 {
        bail!(
            "{} needs administrator rights and the Windows permission prompt was declined. Retry the install and choose Yes.",
            prog.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_default()
        );
    }
    Ok(code)
}

#[cfg(not(windows))]
fn run_windows_line(_prog: &Path, _line: &str, _tick: &mut dyn FnMut(std::time::Duration)) -> Result<i32> {
    bail!("run_windows is only available on Windows")
}

pub fn split_args(s: &str) -> Vec<String> {
    let mut out = vec![];
    let mut cur = String::new();
    let mut q = false;
    for c in s.chars() {
        match c {
            '"' => q = !q,
            c if c.is_whitespace() && !q => {
                if !cur.is_empty() {
                    out.push(std::mem::take(&mut cur));
                }
            }
            c => cur.push(c),
        }
    }
    if !cur.is_empty() {
        out.push(cur);
    }
    out
}

fn install_redists(dir: &Path, s: &Settings, rep: &mut Reporter) {
    if !cfg!(windows) {
        return;
    }
    let mut found = 0;
    for e in WalkDir::new(dir).max_depth(4).into_iter().filter_map(|e| e.ok()) {
        let n = e.file_name().to_string_lossy().to_lowercase();
        let p = e.path();
        let args: Vec<String> = if s.install.install_directx && n == "dxsetup.exe" {
            vec!["/silent".into()]
        } else if s.install.install_vcredist && (n.starts_with("vcredist") || n.starts_with("vc_redist")) && n.ends_with(".exe") {
            vec!["/install".into(), "/quiet".into(), "/norestart".into()]
        } else {
            continue;
        };
        found += 1;
        rep.line(&format!("Redistributable: {}", e.file_name().to_string_lossy()));
        let shown = e.file_name().to_string_lossy().to_string();
        match run_windows_ticking(p, &args, &mut |el| rep.status(&format!("Installing {shown}… {}", fmt_elapsed(el)))) {
            // 1638 = a newer version is already installed, 3010 = done, restart recommended
            Ok(c) if c == 0 || c == 1638 || c == 3010 => rep.line(&format!("  {shown}: ok (exit {c})")),
            Ok(c) => rep.line(&format!("  {shown}: exit code {c} (continuing)")),
            Err(err) => rep.line(&format!("  {shown}: {err:#} (continuing)")),
        }
    }
    if found == 0 {
        rep.line("No DirectX/VC++ redistributables shipped with this game");
    }
}

// ------------------------------------------------------------------ exe detection

pub fn find_game_exe(dir: &Path, title: &str) -> Option<PathBuf> {
    const BAD: &[&str] = &[
        "unins", "setup", "install", "redist", "vcredist", "vc_redist", "dxsetup", "directx", "crash", "report", "update", "patch",
        "config", "settings", "launcherhelper", "dotnet", "physx", "ue4prereq", "uecrashreporter", "easyanticheat", "be_service",
        "cleanup", "helper", "server", "touchup", "quicksfv", "7z", "unrar",
    ];
    let words: Vec<String> = title.to_lowercase().split(|c: char| !c.is_alphanumeric()).filter(|w| w.len() > 2).map(String::from).collect();
    let want_ext = if cfg!(windows) { "exe" } else { "" };
    let mut best: Option<(i64, PathBuf)> = None;
    for e in WalkDir::new(dir).max_depth(6).into_iter().filter_map(|e| e.ok()).filter(|e| e.file_type().is_file()) {
        let p = e.path();
        let x = ext(p);
        let is_exe = x == "exe" || (!cfg!(windows) && (x == "sh" || x == "x86_64" || x == "appimage"));
        if !is_exe || (want_ext == "exe" && x != "exe") {
            continue;
        }
        let n = e.file_name().to_string_lossy().to_lowercase();
        let path_l = p.to_string_lossy().to_lowercase();
        if BAD.iter().any(|b| n.contains(b)) || path_l.contains("_commonredist") || path_l.contains("redist") || path_l.contains("engine\\binaries\\thirdparty") {
            continue;
        }
        let size = e.metadata().map(|m| m.len()).unwrap_or(0) as i64;
        let mut score = (size / (1024 * 1024)).min(200);
        score -= (e.depth() as i64) * 15;
        score += words.iter().filter(|w| n.contains(w.as_str())).count() as i64 * 60;
        if n.contains("shipping") || n.contains("win64") {
            score += 40;
        }
        if n.contains("launcher") {
            score -= 20;
        }
        if best.as_ref().map(|(b, _)| score > *b).unwrap_or(true) {
            best = Some((score, p.to_path_buf()));
        }
    }
    best.map(|b| b.1)
}

/// Main file of a ROM set (e.g. the .cue for a bin/cue game, .m3u for multi-disc).
fn main_rom(dir: &Path) -> Option<PathBuf> {
    let files: Vec<PathBuf> = WalkDir::new(dir).max_depth(3).into_iter().filter_map(|e| e.ok()).filter(|e| e.file_type().is_file()).map(|e| e.path().to_path_buf()).collect();
    for pref in ["m3u", "cue", "gdi", "chd", "iso", "cso", "rvz", "pbp"] {
        if let Some(f) = files.iter().find(|f| ext(f) == pref) {
            return Some(f.clone());
        }
    }
    files.iter().find(|f| platform_from_ext(&f.to_string_lossy()).is_some()).cloned().or_else(|| files.iter().max_by_key(|f| f.metadata().map(|m| m.len()).unwrap_or(0)).cloned())
}

// ------------------------------------------------------------------ entry point

pub fn install(entry: &CatalogEntry, files: &[PathBuf], s: &Settings, rep: &mut Reporter) -> Result<Installed> {
    let total: u64 = files.iter().filter_map(|f| fs::metadata(f).ok()).map(|m| m.len()).sum();
    rep.line(&format!("Installing \"{}\" ({}) from {} file(s), {}", entry.title, entry.platform, files.len(), fmt_bytes(total)));
    let is_rom = entry.install.kind == InstallKind::Rom || entry.platform != "pc";
    if files.is_empty() {
        bail!("nothing was downloaded");
    }

    if is_rom {
        let dest = s.general.rom_dir.join(&entry.platform);
        fs::create_dir_all(&dest)?;
        let multi = files.len() > 1 || files.iter().any(|f| is_archive(f));
        let target_dir = if multi { dest.join(safe_dir_name(&entry.title)) } else { dest.clone() };
        fs::create_dir_all(&target_dir)?;
        for f in files {
            // Many emulators load zipped cartridge ROMs directly; keep those, extract the rest.
            let keep_zip = ext(f) == "zip" && matches!(entry.platform.as_str(), "nes" | "snes" | "gb" | "gbc" | "gba" | "genesis" | "n64" | "mastersystem" | "gamegear" | "pcengine");
            if is_archive(f) && !keep_zip {
                if is_first_volume(f) {
                    rep.line(&format!("Extracting {}", f.file_name().unwrap().to_string_lossy()));
                    extract(f, &target_dir, s.install.limit_2gb, rep)?;
                }
            } else {
                let to = target_dir.join(f.file_name().unwrap());
                rep.line(&format!("Placing {} in {}", f.file_name().unwrap().to_string_lossy(), target_dir.display()));
                move_file(f, &to)?;
            }
        }
        let target = if multi {
            main_rom(&target_dir)
        } else {
            Some(target_dir.join(files[0].file_name().unwrap()))
        };
        match &target {
            Some(t) => rep.line(&format!("ROM ready: {}", t.display())),
            None => rep.line("Couldn't find the main ROM file; pick it in the Library"),
        }
        if s.install.auto_clean {
            for f in files {
                if f.exists() && is_archive(f) {
                    let _ = fs::remove_file(f);
                }
            }
        }
        return Ok(Installed { install_dir: target_dir, target, args: entry.install.args.clone(), is_rom: true });
    }

    // ---- PC
    let install_dir = s.general.install_dir.join(safe_dir_name(&entry.title));
    fs::create_dir_all(&install_dir)?;
    let has_archive = files.iter().any(|f| is_archive(f));
    let mut kind = entry.install.kind;
    if kind == InstallKind::Auto {
        kind = if has_archive {
            InstallKind::Archive
        } else if files.iter().any(|f| matches!(ext(f).as_str(), "exe" | "msi")) && files.len() <= 3 {
            InstallKind::Installer
        } else {
            InstallKind::Portable
        };
    }

    match kind {
        InstallKind::Archive => {
            // Extract into a staging dir first; it may contain a setup.
            let staging = s.general.download_dir.join(format!(".staging-{}", crate::sources::slug(&entry.title)));
            let _ = fs::remove_dir_all(&staging);
            for f in files.iter().filter(|f| is_archive(f) && is_first_volume(f)) {
                rep.line(&format!("Extracting {} into {}", f.file_name().unwrap().to_string_lossy(), staging.display()));
                extract(f, &staging, s.install.limit_2gb, rep)?;
            }
            flatten_single_dir(&staging)?;
            let setup = find_setup(&staging, entry.install.setup.as_deref());
            let looks_like_installer = setup.is_some() && find_game_exe(&staging, &entry.title).map(|e| Some(&e) == setup.as_ref()).unwrap_or(true);
            if entry.install.setup.is_some() || looks_like_installer {
                let setup = setup.unwrap();
                rep.line(&format!("Archive contains an installer: {}", setup.file_name().unwrap().to_string_lossy()));
                run_setup(&setup, &install_dir, s, entry.install.setup_args.as_deref(), rep)?;
                let _ = fs::remove_dir_all(&staging);
            } else {
                rep.line(&format!("Moving game files to {}", install_dir.display()));
                move_tree(&staging, &install_dir)?;
            }
        }
        InstallKind::Installer => {
            let setup = files
                .iter()
                .find(|f| entry.install.setup.as_deref().map(|h| f.file_name().unwrap().to_string_lossy() == h).unwrap_or(false))
                .or_else(|| files.iter().find(|f| matches!(ext(f).as_str(), "exe" | "msi")))
                .cloned()
                .context("no installer found in the download")?;
            rep.line(&format!("Running installer {}", setup.file_name().unwrap().to_string_lossy()));
            run_setup(&setup, &install_dir, s, entry.install.setup_args.as_deref(), rep)?;
        }
        InstallKind::Portable | InstallKind::Auto | InstallKind::Rom => {
            for f in files {
                move_file(f, &install_dir.join(f.file_name().unwrap()))?;
            }
        }
    }

    install_redists(&install_dir, s, rep);

    let target = entry
        .install
        .exe
        .as_ref()
        .map(|e| install_dir.join(e))
        .filter(|p| p.exists())
        .or_else(|| find_game_exe(&install_dir, &entry.title));
    match &target {
        Some(t) => rep.line(&format!("Game executable: {}", t.strip_prefix(&install_dir).unwrap_or(t).display())),
        None => rep.line("Couldn't pick a game executable automatically; set it in the Library"),
    }

    if s.install.auto_clean {
        let mut freed = 0;
        for f in files {
            freed += fs::metadata(f).map(|m| m.len()).unwrap_or(0);
            let _ = fs::remove_file(f);
        }
        rep.line(&format!("Auto-clean: removed downloaded files ({})", fmt_bytes(freed)));
    }
    Ok(Installed { install_dir, target, args: entry.install.args.clone(), is_rom: false })
}

fn move_file(from: &Path, to: &Path) -> Result<()> {
    if from == to {
        return Ok(());
    }
    if let Some(p) = to.parent() {
        fs::create_dir_all(p)?;
    }
    if fs::rename(from, to).is_err() {
        fs::copy(from, to)?;
        let _ = fs::remove_file(from);
    }
    Ok(())
}

fn move_tree(from: &Path, to: &Path) -> Result<()> {
    fs::create_dir_all(to)?;
    for e in fs::read_dir(from)? {
        let e = e?;
        let dest = to.join(e.file_name());
        if fs::rename(e.path(), &dest).is_err() {
            if e.path().is_dir() {
                move_tree(&e.path(), &dest)?;
            } else {
                fs::copy(e.path(), &dest)?;
            }
        }
    }
    let _ = fs::remove_dir_all(from);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn payload_check() {
        let d = std::env::temp_dir().join(format!("loadout-payload-{}", std::process::id()));
        fs::create_dir_all(&d).unwrap();
        let page = d.join("game.part01.rar");
        fs::write(&page, b"\n  <!DOCTYPE html><html><body>Click to download</body></html>").unwrap();
        let err = check_payload(&page, "https://hoster.example/file/abc").unwrap_err().to_string();
        assert!(err.contains("web page") && err.contains("hoster.example"), "{err}");
        assert!(!page.exists(), "bad file is deleted");
        let good = d.join("game.part01.rar");
        fs::write(&good, b"Rar!\x1a\x07\x01\x00rest").unwrap();
        check_payload(&good, "https://x/").unwrap();
        let p2 = d.join("game.part02.rar");
        fs::write(&p2, b"Rar!\x1a\x07\x01\x00 second volume").unwrap();
        check_payload(&p2, "https://x/").unwrap();
        // a later part that's really a hoster's web page is caught too
        let p3 = d.join("game.part03.rar");
        fs::write(&p3, b"<html><body>Wait 30 seconds</body></html>").unwrap();
        assert!(check_payload(&p3, "https://hoster.example/x").is_err());
        let z = d.join("rom.zip");
        fs::write(&z, b"garbage").unwrap();
        assert!(check_payload(&z, "https://x/").is_err());
        let cue = d.join("game.cue");
        fs::write(&cue, b"FILE \"game.bin\" BINARY").unwrap();
        check_payload(&cue, "https://x/").unwrap();
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn volumes() {
        assert!(is_first_volume(Path::new("g.part1.rar")));
        assert!(is_first_volume(Path::new("g.part01.rar")));
        assert!(!is_first_volume(Path::new("g.part02.rar")));
        assert!(is_first_volume(Path::new("g.7z.001")));
        assert!(!is_first_volume(Path::new("g.7z.002")));
        assert!(!is_first_volume(Path::new("g.r00")));
    }

    #[test]
    fn exe_pick_and_zip() {
        let d = std::env::temp_dir().join(format!("loadout-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&d);
        fs::create_dir_all(d.join("Game/bin")).unwrap();
        fs::write(d.join("Game/unins000.exe"), vec![0u8; 10]).unwrap();
        fs::write(d.join("Game/bin/SuperGame.exe"), vec![0u8; 2_000_000]).unwrap();
        fs::write(d.join("Game/bin/CrashReporter.exe"), vec![0u8; 3_000_000]).unwrap();
        if cfg!(windows) {
            assert_eq!(find_game_exe(&d, "Super Game").unwrap().file_name().unwrap(), "SuperGame.exe");
        }
        // zip roundtrip
        let zp = d.join("a.zip");
        {
            let mut z = zip::ZipWriter::new(fs::File::create(&zp).unwrap());
            z.start_file::<_, ()>("inner/rom.sfc", Default::default()).unwrap();
            z.write_all(b"hello").unwrap();
            z.finish().unwrap();
        }
        let mut sink = |_: bool, _: &str| {};
        extract(&zp, &d.join("out"), false, &mut Reporter::new(&mut sink)).unwrap();
        assert_eq!(fs::read(d.join("out/inner/rom.sfc")).unwrap(), b"hello");
        assert_eq!(split_args(r#"/DIR="C:\Games\X Y" /S"#), vec![r"/DIR=C:\Games\X Y", "/S"]);
        assert_eq!(win_arg(r"/D=C:\Games\Some Game"), r"/D=C:\Games\Some Game");
        assert_eq!(win_arg(r"/DIR=C:\Games\Some Game"), r#"/DIR="C:\Games\Some Game""#);
        assert_eq!(win_arg(r"INSTALLDIR=C:\A B"), r#"INSTALLDIR="C:\A B""#);
        assert_eq!(win_arg("/VERYSILENT"), "/VERYSILENT");
        assert_eq!(win_arg(r"C:\x y\setup.msi"), r#""C:\x y\setup.msi""#);
        let _ = fs::remove_dir_all(&d);
    }
}

/// Real-archive tests. Run with LOADOUT_RAR_TEST_DIR pointing at a folder made by `rar`:
///   rar5/  multi-part set   single/game.rar   expected.sha (sha256sum of the unpacked tree)
#[cfg(test)]
mod rar_tests {
    use super::*;

    fn tree_sha(dir: &Path) -> String {
        let out = Command::new("sh")
            .arg("-c")
            .arg("find . -type f -exec sha256sum {} + | sort -k2")
            .current_dir(dir)
            .output()
            .unwrap();
        String::from_utf8_lossy(&out.stdout).to_string()
    }

    fn copy_set(from: &Path, to: &Path) -> PathBuf {
        let _ = fs::remove_dir_all(to);
        fs::create_dir_all(to).unwrap();
        let mut names: Vec<_> = fs::read_dir(from).unwrap().flatten().map(|e| e.file_name()).collect();
        names.sort();
        for n in &names {
            fs::copy(from.join(n), to.join(n)).unwrap();
        }
        to.join(&names[0])
    }

    #[test]
    fn real_rar_sets() {
        let Some(root) = std::env::var_os("LOADOUT_RAR_TEST_DIR").map(PathBuf::from) else {
            eprintln!("LOADOUT_RAR_TEST_DIR not set; skipping");
            return;
        };
        let expected = fs::read_to_string(root.join("expected.sha")).unwrap();
        let work = std::env::temp_dir().join(format!("loadout-rar-{}", std::process::id()));
        let mut log = vec![];
        let mut sink = |keep: bool, m: &str| {
            if keep {
                log.push(m.to_string())
            }
        };

        // 1. full multi-part RAR5 set, opened from part01
        let first = copy_set(&root.join("rar5"), &work.join("a"));
        assert!(is_first_volume(&first), "{first:?}");
        extract(&first, &work.join("a-out"), false, &mut Reporter::new(&mut sink)).unwrap();
        assert_eq!(tree_sha(&work.join("a-out")), expected);

        // 2. single compressed .rar and an old RAR4 sample
        extract(&root.join("single/game.rar"), &work.join("b-out"), false, &mut Reporter::new(&mut sink)).unwrap();
        assert_eq!(tree_sha(&work.join("b-out")), expected);
        extract(&root.join("single/rar4-sample.rar"), &work.join("b4-out"), false, &mut Reporter::new(&mut sink)).unwrap();
        assert!(fs::read_dir(work.join("b4-out")).unwrap().count() > 0);

        // 3. a part is missing
        let first = copy_set(&root.join("rar5"), &work.join("c"));
        let gone = rar_volumes(&first).unwrap()[4].clone();
        fs::remove_file(&gone).unwrap();
        let e = format!("{:#}", extract(&first, &work.join("c-out"), false, &mut Reporter::new(&mut sink)).unwrap_err());
        assert!(e.contains("part 5") && e.contains("missing"), "{e}");

        // 4. a later part is really a web page
        let first = copy_set(&root.join("rar5"), &work.join("d"));
        let bad = rar_volumes(&first).unwrap()[2].clone();
        fs::write(&bad, b"<html><body>Please wait</body></html>").unwrap();
        let e = format!("{:#}", extract(&first, &work.join("d-out"), false, &mut Reporter::new(&mut sink)).unwrap_err());
        assert!(e.contains("isn't a RAR file") && e.contains("part03"), "{e}");

        // 5. the last part was cut off mid-download
        let first = copy_set(&root.join("rar5"), &work.join("e"));
        let last = rar_volumes(&first).unwrap().pop().unwrap();
        let len = fs::metadata(&last).unwrap().len();
        fs::OpenOptions::new().write(true).open(&last).unwrap().set_len(len / 2).unwrap();
        let e = format!("{:#}", extract(&first, &work.join("e-out"), false, &mut Reporter::new(&mut sink)).unwrap_err());
        eprintln!("truncated-part error: {e}");

        drop(sink);
        eprintln!("{}", log.join("\n"));
        let _ = fs::remove_dir_all(&work);
    }
}
