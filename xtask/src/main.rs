//! FastEdit's packaging and release tasks, run as `cargo xtask <command>` (an
//! alias in `.cargo/config.toml`).
//!
//! `package` writes this platform's release asset into `dist/`, named as the
//! ship-shape updater expects for `app_name = "FastEdit"`, and signs it with
//! minisign when `MINISIGN_KEY` (and `MINISIGN_PASSWORD`) are set.

use std::{
    env,
    fs::{self, OpenOptions},
    io::Write,
    path::{Path, PathBuf},
    process::{Command, ExitCode},
};

use shipfitter::{
    Result,
    package::{TarGz, Zip, cargo_build_release},
    sign::Minisign,
};

/// ship-shape's `app_name`: assets are `FastEdit.zip`, `FastEdit.tar.gz` and
/// `FastEdit.dmg`, each with a `.minisig` beside it.
const APP_NAME: &str = "FastEdit";
/// The app's package and executable name.
const BIN: &str = "fastedit";

const USAGE: &str = "\
usage: cargo xtask <command>

  package               build the release app and write this platform's asset
                        into dist/ (FastEdit.zip, FastEdit.tar.gz or
                        FastEdit.dmg), plus FastEdit.*.minisig when MINISIGN_KEY
                        is set (MINISIGN_PASSWORD if the key has one)
  keygen <dir>          make a minisign key pair with a random password:
                        <dir>/fastedit.key, fastedit.pub, fastedit.password
  verify <file> <key>   check <file>.minisig against a public key (a .pub file
                        or the key itself, the .pub file's second line)";

fn main() -> ExitCode {
    let args: Vec<String> = env::args().skip(1).collect();
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    let result = match args.as_slice() {
        ["package"] => package(),
        ["keygen", dir] => keygen(Path::new(dir)),
        ["verify", file, key] => verify(Path::new(file), key),
        _ => {
            eprintln!("{USAGE}");
            return ExitCode::from(2);
        }
    };
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("xtask: {e}");
            ExitCode::FAILURE
        }
    }
}

/// The workspace root.
fn root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .expect("xtask lives in the workspace")
        .to_path_buf()
}

fn target_dir(root: &Path) -> PathBuf {
    env::var_os("CARGO_TARGET_DIR").map_or_else(|| root.join("target"), |dir| root.join(dir))
}

fn package() -> Result<()> {
    let root = root();
    let dist = root.join("dist");
    // Start clean so CI never uploads a stale asset.
    if dist.exists() {
        fs::remove_dir_all(&dist)?;
    }
    fs::create_dir_all(&dist)?;

    let assets = if cfg!(target_os = "macos") {
        package_macos(&root, &dist)?
    } else {
        cargo_build_release(&root, &[BIN])?;
        let release = target_dir(&root).join("release");
        if cfg!(windows) {
            let exe = format!("{BIN}.exe");
            let asset = dist.join(format!("{APP_NAME}.zip"));
            let mut zip = Zip::create(&asset)?;
            zip.file(&release.join(&exe), &exe)?;
            zip.finish()?;
            vec![asset]
        } else {
            let asset = dist.join(format!("{APP_NAME}.tar.gz"));
            let mut tar = TarGz::create(&asset)?;
            tar.file(&release.join(BIN), BIN)?;
            tar.finish()?;
            vec![asset]
        }
    };

    let signer = Minisign::from_env()?;
    for asset in &assets {
        println!("{}", asset.display());
        if let Some(signer) = &signer {
            println!("{}", signer.sign(asset)?.display());
        }
    }
    if signer.is_none() {
        println!("(unsigned: MINISIGN_KEY isn't set)");
    }
    Ok(())
}

/// Bri's `build-mac.sh --dist` builds, signs (ad hoc, or Developer ID with
/// the hardened runtime when `MACOS_SIGN_IDENTITY` is set), notarizes and
/// staples `dist/FastEdit-macos-<arch>.dmg` and `.zip`. ship-shape looks for
/// `FastEdit.dmg`, so the dmg is renamed; the zip stays for manual downloads.
fn package_macos(root: &Path, dist: &Path) -> Result<Vec<PathBuf>> {
    let status = Command::new("sh")
        .arg("build-mac.sh")
        .arg("--dist")
        .current_dir(root)
        .status()?;
    if !status.success() {
        return Err(format!("build-mac.sh --dist failed ({status})").into());
    }
    let mut dmg = None;
    let mut assets = Vec::new();
    for entry in fs::read_dir(dist)? {
        let path = entry?.path();
        let name = path.file_name().unwrap_or_default().to_string_lossy().into_owned();
        if name.starts_with(&format!("{APP_NAME}-macos-")) {
            if name.ends_with(".dmg") {
                dmg = Some(path);
            } else if name.ends_with(".zip") {
                assets.push(path);
            }
        }
    }
    let dmg = dmg.ok_or("build-mac.sh --dist wrote no dmg")?;
    let renamed = dist.join(format!("{APP_NAME}.dmg"));
    fs::rename(&dmg, &renamed)?;
    assets.insert(0, renamed);
    Ok(assets)
}

/// A new minisign key pair, as the files `minisign -G` writes.
struct KeyFiles {
    /// The encrypted secret key, what `MINISIGN_KEY` holds.
    secret: String,
    public: String,
    password: String,
}

fn new_key_pair() -> Result<KeyFiles> {
    let mut bytes = [0u8; 32];
    getrandom::fill(&mut bytes).map_err(|e| format!("no randomness: {e}"))?;
    let password: String = bytes.iter().map(|b| format!("{b:02x}")).collect();
    let pair = minisign::KeyPair::generate_encrypted_keypair(Some(password.clone()))?;
    Ok(KeyFiles {
        secret: pair.sk.to_box(None)?.into_string(),
        public: pair.pk.to_box()?.into_string(),
        password,
    })
}

/// The key itself: the second line of a `.pub` file.
fn public_key_line(public: &str) -> Option<&str> {
    public
        .lines()
        .map(str::trim)
        .find(|line| !line.is_empty() && !line.starts_with("untrusted comment:"))
}

fn keygen(dir: &Path) -> Result<()> {
    let paths = ["fastedit.key", "fastedit.pub", "fastedit.password"].map(|name| dir.join(name));
    if let Some(existing) = paths.iter().find(|path| path.exists()) {
        return Err(format!("{} already exists; not overwriting it", existing.display()).into());
    }
    let keys = new_key_pair()?;
    fs::create_dir_all(dir)?;
    let [key, public, password] = &paths;
    write_new(key, &keys.secret, true)?;
    write_new(public, &keys.public, false)?;
    write_new(password, &keys.password, true)?;
    println!("Wrote {}, {} and {}.", key.display(), public.display(), password.display());
    println!("Public key (for ship-shape's UpdaterConfig::new):");
    println!("{}", public_key_line(&keys.public).ok_or("no public key line")?);
    println!(
        "Store fastedit.key as the MINISIGN_KEY secret and fastedit.password as MINISIGN_PASSWORD,\n\
         e.g. gh secret set MINISIGN_KEY < fastedit.key; gh secret set MINISIGN_PASSWORD < fastedit.password"
    );
    Ok(())
}

/// Writes a file that mustn't exist yet; `private` ones are owner-only on Unix.
fn write_new(path: &Path, contents: &str, private: bool) -> Result<()> {
    let mut options = OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    if private {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    #[cfg(not(unix))]
    let _ = private;
    let mut file = options
        .open(path)
        .map_err(|e| format!("{}: {e}", path.display()))?;
    file.write_all(contents.as_bytes())?;
    Ok(())
}

/// Checks `file` against `file.minisig` the way ship-shape does.
fn verify(file: &Path, key: &str) -> Result<()> {
    let key_text = if Path::new(key).is_file() {
        fs::read_to_string(key)?
    } else {
        key.to_string()
    };
    let key = public_key_line(&key_text).ok_or("no public key given")?;
    let mut signature_path = file.as_os_str().to_owned();
    signature_path.push(".minisig");
    let signature = minisign_verify::Signature::decode(&fs::read_to_string(&signature_path)?)?;
    minisign_verify::PublicKey::from_base64(key)?.verify(&fs::read(file)?, &signature, false)?;
    println!("{}: signature OK ({})", file.display(), signature.trusted_comment());
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A key from `keygen` signs through shipfitter (as CI does with
    /// MINISIGN_KEY) and verifies with minisign-verify (as ship-shape does).
    #[test]
    fn keygen_keys_sign_and_verify() {
        let keys = new_key_pair().unwrap();
        assert_eq!(keys.password.len(), 64);
        assert!(keys.secret.starts_with("untrusted comment:"));

        let dir = env::temp_dir().join(format!("fastedit-xtask-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let file = dir.join("FastEdit.zip");
        fs::write(&file, b"release contents").unwrap();

        assert!(Minisign::new(&keys.secret, Some("wrong")).is_err());
        let signer = Minisign::new(&keys.secret, Some(&keys.password)).unwrap();
        let signature_path = signer.sign(&file).unwrap();
        assert_eq!(signature_path, dir.join("FastEdit.zip.minisig"));

        let public = public_key_line(&keys.public).unwrap();
        assert!(public.starts_with("RW"));
        verify(&file, public).unwrap();
        fs::write(&file, b"tampered").unwrap();
        assert!(verify(&file, public).is_err());
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn keygen_refuses_to_overwrite() {
        let dir = env::temp_dir().join(format!("fastedit-xtask-keygen-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("fastedit.pub"), "keep me").unwrap();
        assert!(keygen(&dir).is_err());
        assert_eq!(fs::read_to_string(dir.join("fastedit.pub")).unwrap(), "keep me");
        assert!(!dir.join("fastedit.key").exists());
        fs::remove_dir_all(&dir).unwrap();
    }
}
