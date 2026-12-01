//! On-device preparation in a child process, with one JVM at a time.
use super::{BYTES_DONE, FILES_DONE, Ordering, Path, PathBuf, Value};
use super::{counters, digest_file, download, download_checked, fs, hex, sha1_file, stage};
use jni::JNIEnv;
use jni::objects::JString;
use sha1::{Digest, Sha1};
use sha2::Sha256;
use std::io::{BufRead, BufReader, Write};
use std::process::{Command, Stdio};

const JRE_SIZE: u64 = 48_824_455;
const JRE_SHA256: &str = "2d2ed1cb285ea31fc7cccd20956e68e304ff95fc945b4f877e4f9ccae1e4f884";
const BUNDLE: &str = "assets/horizon-exporters.zip";

pub(super) struct Paths {
    cache: PathBuf,
    native: PathBuf,
    apk: PathBuf,
}

impl Paths {
    pub(super) fn resolve(env: &mut JNIEnv) -> Result<Self, String> {
        let read_cache = (|| -> jni::errors::Result<String> {
            let key = env.new_string("java.io.tmpdir")?;
            let path = env
                .call_static_method(
                    "java/lang/System",
                    "getProperty",
                    "(Ljava/lang/String;)Ljava/lang/String;",
                    &[(&key).into()],
                )?
                .l()?;
            let path = JString::from(path);
            let value = env.get_string(&path)?.into();
            Ok(value)
        })();
        let cache = PathBuf::from(read_cache.map_err(|error| {
            if env.exception_check().unwrap_or(false) {
                let _ = env.exception_clear();
            }
            format!("Cannot read the Android application cache directory: {error}")
        })?);
        if !cache.is_absolute() || cache.file_name().is_none_or(|name| name != "cache") {
            return Err("Android did not provide a private application cache directory".into());
        }

        // build_apk.sh makes one base APK with extracted native libraries in lib/<abi>.
        let mut info = std::mem::MaybeUninit::<libc::Dl_info>::uninit();
        let library = unsafe {
            let address = Self::resolve as *const () as *const libc::c_void;
            if libc::dladdr(address, info.as_mut_ptr()) == 0 {
                return Err("Cannot locate the installed Horizon native library".into());
            }
            let info = info.assume_init();
            if info.dli_fname.is_null() {
                return Err("The installed Horizon native library has no path".into());
            }
            use std::os::unix::ffi::OsStrExt;
            let bytes = std::ffi::CStr::from_ptr(info.dli_fname).to_bytes();
            PathBuf::from(std::ffi::OsStr::from_bytes(bytes))
        };
        let native = library
            .parent()
            .ok_or("The Horizon native library has no directory")?;
        let install = native
            .parent()
            .filter(|path| path.file_name().is_some_and(|name| name == "lib"))
            .and_then(Path::parent)
            .ok_or("The APK must extract its Horizon native libraries")?;
        Ok(Self {
            cache,
            native: native.to_path_buf(),
            apk: install.join("base.apk"),
        })
    }
}

fn remove_dir(path: &Path) -> std::io::Result<()> {
    match fs::remove_dir_all(path) {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        result => result,
    }
}

fn checked_download(
    agent: &ureq::Agent,
    url: &str,
    target: &Path,
    sha1: &str,
    size: u64,
) -> Result<(), String> {
    if sha1_file(target).as_deref() == Some(sha1) {
        BYTES_DONE.fetch_add(size, Ordering::Relaxed);
    } else {
        download(agent, url, target, Some(sha1))?;
    }
    FILES_DONE.fetch_add(1, Ordering::Relaxed);
    Ok(())
}

pub(super) fn run(
    paths: Result<Paths, String>,
    agent: &ureq::Agent,
    home: &Path,
    resources: &Path,
    jar: &Path,
    manifest: &[u8],
    lock: &Value,
) -> Result<(), String> {
    stage("java");
    counters(1, JRE_SIZE);
    let (paths, root, java) = (|| {
        let paths = paths?;
        let root = paths.cache.join("horizon-prepare");
        let java = install_java(agent, &paths, &root)?;
        Ok::<_, String>((paths, root, java))
    })()
    .map_err(|e| format!("java: {e}"))?;

    stage("server");
    download_dependencies(agent, &root, manifest, lock).map_err(|e| format!("server: {e}"))?;

    stage("prepare");
    counters(horizon_prepare::STAGES as usize, 0);
    prepare(&paths, &root, &java, home, resources, jar).map_err(|e| format!("prepare: {e}"))?;
    if !resources.join("horizon-resources.json").is_file()
        || !resources.join("facts.json").is_file()
    {
        return Err("prepare: Required resource files are missing".into());
    }

    stage("cleanup");
    counters(1, 0);
    remove_dir(&root)
        .map_err(|e| format!("prepare: Could not clean up {}: {e}", root.display()))?;
    FILES_DONE.store(1, Ordering::Relaxed);
    Ok(())
}

fn install_java(agent: &ureq::Agent, paths: &Paths, root: &Path) -> Result<PathBuf, String> {
    if !paths.native.join("libhorizonjava.so").is_file() {
        return Err(
            "On-device Java requires the arm64 APK. Use a derived pack on this device.".into(),
        );
    }
    let zip = root.join("jre.zip");
    let valid = |path: &Path| {
        fs::metadata(path).is_ok_and(|m| m.len() == JRE_SIZE)
            && digest_file::<Sha256>(path).as_deref() == Some(JRE_SHA256)
    };
    if valid(&zip) {
        BYTES_DONE.store(JRE_SIZE, Ordering::Relaxed);
    } else {
        download_checked(
            agent,
            horizon_addresses::ANDROID_JRE,
            &zip,
            valid,
            "JRE size or SHA-256 mismatch",
        )?;
    }
    let java = root.join("java");
    if !java.is_dir() {
        let tmp = root.join("java-unpacking");
        remove_dir(&tmp).map_err(|e| e.to_string())?;
        extract_zip(fs::File::open(&zip).map_err(|e| e.to_string())?, &tmp)
            .map_err(|e| format!("Could not unpack the JRE: {e}"))?;
        fs::rename(&tmp, &java).map_err(|e| e.to_string())?;
    }
    FILES_DONE.store(1, Ordering::Relaxed);
    Ok(java)
}

fn extract_zip(reader: impl std::io::Read + std::io::Seek, target: &Path) -> Result<(), String> {
    let mut archive = zip::ZipArchive::new(reader).map_err(|e| e.to_string())?;
    archive.extract(target).map_err(|e| e.to_string())
}

fn download_dependencies(
    agent: &ureq::Agent,
    root: &Path,
    manifest: &[u8],
    lock: &Value,
) -> Result<(), String> {
    let pinned = &lock["minecraft"];
    let hash = hex(&Sha1::digest(manifest));
    if pinned["manifest_sha1"] != hash
        && !pinned["accepted_manifest_sha1"]
            .as_array()
            .is_some_and(|list| list.iter().any(|sha| sha == &hash))
    {
        return Err("The version manifest does not match the pinned 26.3 release".into());
    }
    let version: Value = serde_json::from_slice(manifest).map_err(|e| e.to_string())?;
    let server = &version["downloads"]["server"];
    let sha1 = pinned["server_sha1"]
        .as_str()
        .ok_or("Missing pinned server checksum")?;
    if server["sha1"].as_str() != Some(sha1) {
        return Err("The server download does not match the pinned 26.3 release".into());
    }
    let libraries = horizon_prepare::artifacts::android_client_downloads(
        std::str::from_utf8(manifest).map_err(|e| e.to_string())?,
    )?;
    let size = server["size"].as_u64().unwrap_or(0);
    counters(
        libraries.len() + 1,
        size + libraries.iter().map(|dep| dep.3).sum::<u64>(),
    );
    checked_download(
        agent,
        server["url"].as_str().ok_or("Missing server URL")?,
        &root.join("server.jar"),
        sha1,
        size,
    )?;
    for (path, url, sha1, size) in libraries {
        checked_download(agent, &url, &root.join("libraries").join(path), &sha1, size)?;
    }
    fs::write(root.join("manifest.json"), manifest).map_err(|e| e.to_string())
}

fn prepare(
    paths: &Paths,
    root: &Path,
    java: &Path,
    home: &Path,
    resources: &Path,
    jar: &Path,
) -> Result<(), String> {
    let apk = fs::File::open(&paths.apk).map_err(|e| e.to_string())?;
    let mut apk = zip::ZipArchive::new(apk).map_err(|e| e.to_string())?;
    let mut bundle = apk
        .by_name(BUNDLE)
        .map_err(|e| format!("Missing APK exporter bundle: {e}"))?;
    let mut bytes = Vec::with_capacity(bundle.size() as usize);
    std::io::Read::read_to_end(&mut bundle, &mut bytes).map_err(|e| e.to_string())?;
    extract_zip(std::io::Cursor::new(bytes), root)?;
    if !horizon_prepare::exporters::available(root) {
        return Err("The APK's exporter bundle failed verification".into());
    }

    let tmp = root.join("tmp");
    fs::create_dir_all(&tmp).map_err(|e| e.to_string())?;
    let logs = home.join("logs");
    fs::create_dir_all(&logs).map_err(|e| e.to_string())?;
    let log_path = logs.join("prepare.log");
    let mut log = fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&log_path)
        .map_err(|e| e.to_string())?;
    let mut child = Command::new(paths.native.join("libhorizonprepare.so"))
        .args(["--prepare", "--progress", "json", "--root"])
        .arg(root)
        .arg("--output")
        .arg(resources)
        .arg("--version-json")
        .arg(root.join("manifest.json"))
        .arg("--client-jar")
        .arg(jar)
        .arg("--server-jar")
        .arg(root.join("server.jar"))
        .arg("--libraries-dir")
        .arg(root.join("libraries"))
        .arg("--assets-dir")
        .arg(root)
        .env("HOME", root)
        .env("JAVA_HOME", java)
        .env("HORIZON_JAVA", paths.native.join("libhorizonjava.so"))
        .env(
            "LD_LIBRARY_PATH",
            // JLI re-execs bin/java if the VM directory is present but not first.
            // Android prohibits that exec from the app's private files directory.
            format!("{0}/lib/server:{0}/lib", java.display()),
        )
        .env("TMPDIR", &tmp)
        .env(
            "JAVA_TOOL_OPTIONS",
            format!("-Djava.io.tmpdir={}", tmp.display()),
        )
        .env("HORIZON_PREPARE_JOBS", "1")
        .current_dir(root)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(log.try_clone().map_err(|e| e.to_string())?)
        .spawn()
        .map_err(|e| format!("Could not start horizon-prepare: {e}"))?;
    let mut last_error = None;
    let log_result = BufReader::new(child.stdout.take().unwrap())
        .lines()
        .try_for_each(|line| {
            let line = line?;
            if let Ok(event) = serde_json::from_str::<Value>(&line) {
                if let Some(fraction) = event["fraction"].as_f64() {
                    let done = (fraction * f64::from(horizon_prepare::STAGES)).round() as usize;
                    FILES_DONE.store(done, Ordering::Relaxed);
                }
                if let Some(error) = event["error"].as_str() {
                    last_error = Some(error.to_string());
                }
            }
            writeln!(log, "{line}")
        });
    if log_result.is_err() {
        let _ = child.kill();
    }
    let status = child
        .wait()
        .map_err(|e| format!("Could not wait for horizon-prepare: {e}"))?;
    log_result.map_err(|e| format!("Could not write {}: {e}", log_path.display()))?;
    if !status.success() {
        return Err(format!(
            "{} (see {})",
            last_error.unwrap_or_else(|| format!("horizon-prepare exited with {status}")),
            log_path.display()
        ));
    }
    Ok(())
}
