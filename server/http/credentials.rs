//! Key and certificate files for the local service on Unix.
use super::{WAITING, names};
use anyhow::{Result, bail, ensure};
use rustls::{
    ServerConfig,
    pki_types::PrivatePkcs8KeyDer,
    server::{ClientHello, ResolvesServerCert},
    sign::CertifiedKey,
};
use std::{
    fs::{self, File},
    io::{self, ErrorKind, Read, Write},
    net::Ipv4Addr,
    os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt},
    path::{Path, PathBuf},
    sync::Arc,
    time::{Duration, Instant, SystemTime},
};

pub(super) const DAY: Duration = Duration::from_secs(24 * 60 * 60);
/// Apple's browsers reject server certificates valid for more than 398 days. The first of
/// these days is yesterday, for devices whose clocks run behind.
const CERTIFICATE_DAYS: u32 = 397;
/// Every holder of a cache lock writes a few small files and lets go, so a longer
/// hold means another process has stalled with it.
pub(super) const HOLDING: Duration = Duration::from_secs(if cfg!(test) { 1 } else { 10 });
fn owned(file: &File) -> io::Result<fs::Metadata> {
    let meta = file.metadata()?;
    if meta.is_file() && meta.nlink() == 1 && meta.uid() == unsafe { libc::geteuid() } {
        Ok(meta)
    } else {
        Err(ErrorKind::InvalidData.into())
    }
}

fn lock_file(folder: &Path) -> Result<File> {
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(folder)?;
    let meta = folder.symlink_metadata()?;
    ensure!(
        meta.is_dir() && meta.uid() == unsafe { libc::geteuid() },
        "Use a service folder owned by this user without links."
    );
    // Never follow a link or block on a pipe in place of the lock.
    let lock = fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(folder.join("lock"))?;
    owned(&lock)?;
    Ok(lock)
}

/// Another process kept a cache folder locked past [`HOLDING`]. Its message is the whole
/// repair step, so callers pass it on without adding one of their own.
#[derive(Debug)]
pub(super) struct Stalled(PathBuf);

impl std::fmt::Display for Stalled {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "Stop the other Boubou that uses {}, then retry. It has kept that folder locked for {} seconds.",
            self.0.display(),
            HOLDING.as_secs()
        )
    }
}

impl std::error::Error for Stalled {}

/// Makes `folder` and holds it until the returned file is dropped, so that two starts at once
/// do not both write a secret there. A start gives up after [`HOLDING`].
pub(super) fn hold(folder: &Path) -> Result<File> {
    let lock = lock_file(folder)?;
    let until = Instant::now() + HOLDING;
    while let Err(error) = fs2::FileExt::try_lock_exclusive(&lock) {
        if error.kind() != ErrorKind::WouldBlock {
            return Err(error.into());
        }
        if Instant::now() >= until {
            return Err(Stalled(folder.to_owned()).into());
        }
        std::thread::sleep(WAITING);
    }
    Ok(lock)
}

/// Like [`hold`], but waits as long as it takes, for work in the background that must not
/// lose what it is about to save.
pub(super) fn hold_until_free(folder: &Path) -> Result<File> {
    let lock = lock_file(folder)?;
    fs2::FileExt::lock_exclusive(&lock)?;
    Ok(lock)
}

/// Check the opened file itself before truncating it. A hard link must never
/// redirect a secret or cause us to truncate somebody else's file.
pub(super) fn private(path: &Path) -> io::Result<File> {
    let mut options = fs::OpenOptions::new();
    options
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    let file = options.open(path)?;
    owned(&file)?;
    file.set_permissions(fs::Permissions::from_mode(0o600))?;
    file.set_len(0)?;
    Ok(file)
}

pub(super) fn random_key() -> Result<String> {
    let mut bytes = [0; 16];
    File::open("/dev/urandom")?.read_exact(&mut bytes)?;
    Ok(boubou_runtime::assets::hex(&bytes))
}

/// The key that lets a visitor talk. It is made once and kept, so a bookmarked link or a
/// robot's settings keep working across starts. Deleting its file replaces it.
pub(super) fn key(cache: &Path) -> Result<String> {
    let folder = cache.join("serve");
    let _held = hold(&folder).map_err(|error| {
        // Such as a folder that one start with sudo made. Its key is fine, so keep it.
        let denied = error
            .downcast_ref::<io::Error>()
            .is_some_and(|error| error.kind() == ErrorKind::PermissionDenied);
        if denied {
            error.context(format!(
                "Boubou cannot use the folder {}. Make sure the user running Boubou owns that \
                 folder and everything in it, then retry.",
                folder.display()
            ))
        } else {
            error
        }
    })?;
    let stored = folder.join("key");
    let damaged = || {
        format!(
            "The key in {} is damaged. Delete that file and retry.",
            stored.display()
        )
    };
    let unreadable = |error: io::Error| {
        // The key itself is fine, and apps may have saved it.
        let step = if error.kind() == ErrorKind::PermissionDenied {
            format!(
                "Boubou cannot read the key in {}. Make sure the user running Boubou owns that \
                 file and has read access to it, then retry.",
                stored.display()
            )
        } else {
            damaged()
        };
        anyhow::Error::new(error).context(step)
    };
    if !stored.try_exists()? {
        let fresh = random_key()?;
        fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&stored)?
            .write_all(fresh.as_bytes())?;
    }
    // A service points apps at this file instead of printing the key, so it must stay private.
    let file = fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(&stored)
        .map_err(unreadable)?;
    let metadata = owned(&file).map_err(unreadable)?;
    ensure!(metadata.len() <= 64, damaged());
    let mode = metadata.permissions().mode();
    ensure!(
        mode & 0o077 == 0,
        "Other users can read the key in {0}. Run `chmod 600 {0}` and retry.",
        stored.display()
    );
    // Something that is no file or not text is as damaged as the wrong length.
    let mut key = Vec::new();
    file.take(65).read_to_end(&mut key).map_err(unreadable)?;
    ensure!(key.len() <= 64, damaged());
    let key = String::from_utf8_lossy(&key).trim().to_owned();
    if key.len() != 32 || !key.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        bail!(damaged());
    }
    Ok(key)
}

/// Read the private key through the same kind of file that writes it.
pub(super) fn read_secret(path: &Path) -> Result<Vec<u8>> {
    let file = File::options()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)?;
    let metadata = owned(&file)?;
    ensure!(
        metadata.mode() & 0o077 == 0 && metadata.len() <= 65536,
        "Invalid private key file."
    );
    let mut bytes = Vec::new();
    file.take(metadata.len() + 1).read_to_end(&mut bytes)?;
    ensure!(
        bytes.len() as u64 == metadata.len(),
        "Private key changed while reading."
    );
    Ok(bytes)
}

/// This computer's address on a local network such as Wi-Fi or Ethernet, if it has one.
pub(super) fn network_address() -> Option<Ipv4Addr> {
    let mut list = std::ptr::null_mut();
    if unsafe { libc::getifaddrs(&mut list) } != 0 {
        return None;
    }
    let mut found = None;
    let mut next = list;
    while let Some(interface) = unsafe { next.as_ref() } {
        next = interface.ifa_next;
        // Wi-Fi and Ethernet broadcast; VPN tunnels are point-to-point.
        let wanted = libc::IFF_UP | libc::IFF_RUNNING | libc::IFF_BROADCAST;
        let flags = interface.ifa_flags as libc::c_int;
        let address = interface.ifa_addr;
        if flags & (wanted | libc::IFF_LOOPBACK | libc::IFF_POINTOPOINT) != wanted
            || address.is_null()
            || libc::c_int::from(unsafe { (*address).sa_family }) != libc::AF_INET
        {
            continue;
        }
        let address = unsafe { address.cast::<libc::sockaddr_in>().read_unaligned() };
        let address = Ipv4Addr::from(u32::from_be(address.sin_addr.s_addr));
        if address.is_private() {
            found.get_or_insert(address);
        }
    }
    unsafe { libc::freeifaddrs(list) };
    found
}

/// Chooses the certificate a browser is shown: the one for this computer's names when it
/// asked for one of them, and Boubou's own for its address otherwise.
#[derive(Debug)]
struct Certificates {
    own: Arc<CertifiedKey>,
    names: Option<Arc<names::Names>>,
}

impl ResolvesServerCert for Certificates {
    fn resolve(&self, hello: ClientHello<'_>) -> Option<Arc<CertifiedKey>> {
        let asked = hello.server_name().zip(self.names.as_ref());
        let named = asked.and_then(|(name, names)| names.certificate_for(name));
        Some(named.unwrap_or_else(|| self.own.clone()))
    }
}

/// HTTPS for this computer's names, through `names`, and for `address`, with a certificate and
/// key Boubou makes for it. Those are made once and kept, so a browser that was told to trust
/// the certificate keeps trusting it.
pub(super) fn identity(
    cache: &Path,
    address: Ipv4Addr,
    names: Option<Arc<names::Names>>,
) -> Result<Arc<ServerConfig>> {
    let folder = cache.join("serve").join(address.to_string());
    let (certificate, key) = (folder.join("certificate.der"), folder.join("key.der"));
    // Until the pair is read: two starts at once must not mix one's key with the other's
    // certificate.
    let _held = hold(&folder)?;
    let current = key.is_file()
        && fs::metadata(&certificate)
            .and_then(|file| file.modified())
            .is_ok_and(|made| made.elapsed().unwrap_or(Duration::MAX) < DAY * 365);
    if !current {
        let pair = rcgen::KeyPair::generate()?;
        let mut request = rcgen::CertificateParams::new([address.to_string()])?;
        request.distinguished_name = rcgen::DistinguishedName::new();
        request
            .distinguished_name
            .push(rcgen::DnType::CommonName, "Boubou");
        request.not_before = (SystemTime::now() - DAY).into();
        request.not_after = (SystemTime::now() + DAY * (CERTIFICATE_DAYS - 1)).into();
        request.extended_key_usages = vec![rcgen::ExtendedKeyUsagePurpose::ServerAuth];
        let made = request.self_signed(&pair)?;
        private(&key)?.write_all(&pair.serialize_der())?;
        // Written last: its presence marks a complete pair.
        private(&certificate)?.write_all(made.der())?;
    }
    let key = PrivatePkcs8KeyDer::from(read_secret(&key)?);
    let builder = ServerConfig::builder();
    // Checks that the stored key belongs to the stored certificate.
    let own = CertifiedKey::from_der(
        vec![fs::read(certificate)?.into()],
        key.into(),
        builder.crypto_provider(),
    )?;
    let certificates = Certificates {
        own: Arc::new(own),
        names,
    };
    let config = builder
        .with_no_client_auth()
        .with_cert_resolver(Arc::new(certificates));
    Ok(Arc::new(config))
}
