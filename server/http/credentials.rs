//! The account owns the service credentials, independently of model files.
use super::WAITING;
#[cfg(unix)]
use super::names;
#[cfg(windows)]
use super::windows::{lock_file, read_key, read_secret};
use anyhow::{Result, ensure};
use rustls::{
    ServerConfig,
    client::{WebPkiServerVerifier, danger::ServerCertVerifier},
    pki_types::{CertificateDer, PrivatePkcs8KeyDer, UnixTime, pem::PemObject},
    server::{ClientHello, ResolvesServerCert},
    sign::CertifiedKey,
};
#[cfg(unix)]
use std::io::{ErrorKind, Read};
#[cfg(unix)]
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt};
use std::{
    fs::{self, File},
    io::{self, Write},
    net::{IpAddr, Ipv4Addr},
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    time::{Duration, Instant, SystemTime},
};

pub(super) const DAY: Duration = Duration::from_secs(24 * 60 * 60);
/// Apple's browsers reject server certificates valid for more than 398 days. The first of
/// these days is yesterday, for devices whose clocks run behind.
const CERTIFICATE_DAYS: u32 = 397;
/// Every holder of a cache lock writes a few small files and lets go, so a longer
/// hold means another process has stalled with it.
pub(super) const HOLDING: Duration = Duration::from_secs(if cfg!(test) { 1 } else { 10 });

#[cfg(unix)]
fn owned(file: &File) -> io::Result<fs::Metadata> {
    let meta = file.metadata()?;
    if meta.is_file() && meta.nlink() == 1 && meta.uid() == unsafe { libc::geteuid() } {
        Ok(meta)
    } else {
        Err(ErrorKind::InvalidData.into())
    }
}

#[cfg(unix)]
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
    if meta.mode() & 0o077 != 0 {
        fs::set_permissions(folder, fs::Permissions::from_mode(0o700))?;
    }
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
    while let Err(error) = lock.try_lock() {
        if let fs::TryLockError::Error(error) = error {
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
#[cfg(unix)]
pub(super) fn hold_until_free(folder: &Path) -> Result<File> {
    let lock = lock_file(folder)?;
    lock.lock()?;
    Ok(lock)
}

/// Check the opened file itself before truncating it. A hard link must never
/// redirect a secret or cause us to truncate somebody else's file.
#[cfg(unix)]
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

#[cfg(unix)]
fn random_key() -> Result<String> {
    let mut bytes = [0; 16];
    File::open("/dev/urandom")?.read_exact(&mut bytes)?;
    Ok(boubou_runtime::hex(&bytes))
}

/// The containing directory is locked. Publish only complete private files.
fn publish(path: &Path, bytes: &[u8]) -> Result<()> {
    let next = path.with_added_extension("new");
    #[cfg(unix)]
    let mut file = private(&next)?;
    #[cfg(windows)]
    let mut file = {
        if next.try_exists()? {
            read_secret(&next)?;
            fs::remove_file(&next)?;
        }
        boubou_runtime::platform::files::private::create(&next)?
    };
    file.write_all(bytes)?;
    file.sync_all()?;
    drop(file);
    boubou_runtime::platform::files::replace(&next, path, &|| Ok(()))
}

#[cfg(unix)]
fn read_key(stored: &Path) -> Result<String> {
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
    // A service points apps at this file instead of printing the key, so it must stay private.
    let file = fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(stored)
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
        anyhow::bail!(damaged());
    }
    Ok(key)
}

/// Read the private key through the same kind of file that writes it.
#[cfg(unix)]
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

#[cfg(windows)]
fn random_key() -> Result<String> {
    boubou_runtime::platform::random_hex::<32>()
}

/// Only the default account can inherit the former Unix service identity.
#[cfg(unix)]
fn previous_service(cache: &Path) -> Result<Option<PathBuf>> {
    use boubou_runtime::models::cache::{account_root, previous_cli};
    if !account_root().is_ok_and(|data| data == cache) {
        return Ok(None);
    }
    let Some(dir) = previous_cli()? else {
        return Ok(None);
    };
    let folder = dir.join("serve");
    if dir == cache || !folder.try_exists()? {
        return Ok(None);
    }
    let meta = folder.symlink_metadata()?;
    ensure!(
        meta.is_dir() && meta.uid() == unsafe { libc::geteuid() },
        "Invalid previous service folder."
    );
    Ok(Some(folder))
}

/// Keep the advertised name and address certificate on the first LAN start.
/// Never enumerate files from the old store or import them with models.
#[cfg(unix)]
pub(super) fn inherit_lan(cache: &Path, name: &str, certificate: &str) -> Result<()> {
    let folder = cache.join("serve").join(name);
    let key = folder.join("key.der");
    if key.try_exists()? {
        return Ok(());
    }
    let Some(old) = previous_service(cache)? else {
        return Ok(());
    };
    let old = old.join(name);
    if !old.join("key.der").try_exists()? {
        return Ok(());
    }
    let _source = hold(&old)?;
    let _target = hold(&folder)?;
    if key.try_exists()? {
        return Ok(());
    }
    let bytes = read_secret(&old.join("key.der"))?;
    rcgen::KeyPair::try_from(bytes.as_slice())?;
    if old.join(certificate).try_exists()? {
        publish(
            &folder.join(certificate),
            &read_secret(&old.join(certificate))?,
        )?;
    }
    publish(&key, &bytes)
}

fn previous_key(cache: &Path) -> Result<Option<String>> {
    if cache.join("serve/127.0.0.1").try_exists()? {
        return Ok(None);
    }
    #[cfg(unix)]
    let old = match previous_service(cache)? {
        Some(folder) => folder.join("key"),
        None => return Ok(None),
    };
    #[cfg(windows)]
    let old = cache.join("api-key");
    if old.try_exists()? {
        Ok(Some(read_key(&old)?))
    } else {
        Ok(None)
    }
}

/// Serialize binding the socket through publishing a ready connection. A
/// concurrent start can then verify the owner even on the first launch.
pub(super) fn start(folder: &Path) -> Result<File> {
    hold(folder).map_err(|error| {
        if error
            .downcast_ref::<io::Error>()
            .is_some_and(|error| error.kind() == io::ErrorKind::PermissionDenied)
        {
            error.context(format!(
                "Boubou cannot use the folder {}. Make sure the user running Boubou owns that \
                 folder and everything in it, then retry.",
                folder.display()
            ))
        } else {
            error
        }
    })
}

#[cfg(test)]
pub(super) fn key(cache: &Path) -> Result<String> {
    let _guard = start(&cache.join("serve"))?;
    load_key(cache)
}

/// Caller holds the service lock.
pub(super) fn load_key(cache: &Path) -> Result<String> {
    let stored = cache.join("serve/key");
    if !stored.try_exists()? {
        let key = match previous_key(cache)? {
            Some(key) => key,
            None => random_key()?,
        };
        #[cfg(windows)]
        let key = key + "\n";
        publish(&stored, key.as_bytes())?;
    }
    read_key(&stored)
}

/// This computer's address on a local network such as Wi-Fi or Ethernet, if it has one.
#[cfg(unix)]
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
    folder: PathBuf,
    address: Ipv4Addr,
    own: Mutex<Identity>,
    #[cfg(unix)]
    names: Option<Arc<names::Names>>,
}

impl ResolvesServerCert for Certificates {
    fn resolve(&self, _hello: ClientHello<'_>) -> Option<Arc<CertifiedKey>> {
        #[cfg(unix)]
        if let Some((name, names)) = _hello.server_name().zip(self.names.as_ref())
            && let Some(certificate) = names.certificate_for(name)
        {
            return Some(certificate);
        }
        // A second service on a custom port can renew our shared certificate.
        // Switch only on a new handshake. Existing streams keep their keys.
        let mut own = self.own.lock().ok()?;
        let path = self.folder.join(certificate_name(self.address));
        let changed =
            certificate(&path, self.address).is_ok_and(|der| own.key.cert.first() != Some(&der));
        if changed || own.checked.elapsed() >= DAY {
            *own = load_identity(&self.folder, self.address).ok()?;
        }
        Some(own.key.clone())
    }
}

#[derive(Debug)]
struct Identity {
    key: Arc<CertifiedKey>,
    checked: Instant,
}

/// Paths in the connection record are relative to the private service directory.
pub(super) const PEM: &str = "127.0.0.1/certificate.pem";

fn connection(default_serve: bool) -> serde_json::Value {
    serde_json::json!({
        "version": 1,
        "url": format!("https://127.0.0.1:{}", crate::DEFAULT_PORT),
        "certificate": PEM,
        "key": "key",
        "default_serve": default_serve,
    })
}

/// Only the owner of the default socket publishes discovery. An explicit
/// port gets the same local trust but never replaces this address.
pub(super) fn publish_connection(folder: &Path, default_serve: bool) -> Result<()> {
    let path = folder.join("connection.json");
    let bytes = serde_json::to_vec(&connection(default_serve))?;
    // Windows readers may have the record open without delete sharing.
    if read_secret(&path).is_ok_and(|old| old == bytes) {
        return Ok(());
    }
    publish(&path, &bytes)
}

/// Read only. Never create credentials on behalf of a listener we do not own.
pub(crate) fn local_credentials(cache: &Path, port: u16) -> Result<(reqwest::Certificate, String)> {
    let folder = cache.join("serve");
    if port == crate::DEFAULT_PORT {
        let bytes = read_secret(&folder.join("connection.json"))?;
        ensure!(
            serde_json::from_slice::<serde_json::Value>(&bytes)? == connection(true),
            "Unexpected local service record."
        );
    }
    let pem = read_secret(&folder.join(PEM))?;
    Ok((
        reqwest::Certificate::from_pem(&pem)?,
        read_key(&folder.join("key"))?,
    ))
}

/// Loopback clients and the listener use the same PEM. Keep the existing
/// DER format of the address certificate that LAN clients already trust.
pub(super) fn certificate_name(address: Ipv4Addr) -> &'static str {
    if address.is_loopback() {
        "certificate.pem"
    } else {
        "certificate.der"
    }
}

pub(super) fn certificate(path: &Path, address: Ipv4Addr) -> Result<CertificateDer<'static>> {
    let bytes = read_secret(path)?;
    if address.is_loopback() {
        Ok(CertificateDer::from_pem_slice(&bytes)?)
    } else {
        Ok(bytes.into())
    }
}

/// The modification time can change on restore. Validate the actual
/// certificate now and a month out, leaving time to renew it on startup.
fn current(der: &CertificateDer<'_>, address: Ipv4Addr) -> Result<()> {
    let mut roots = rustls::RootCertStore::empty();
    roots.add(der.clone().into_owned())?;
    let verifier = WebPkiServerVerifier::builder(Arc::new(roots)).build()?;
    let name = IpAddr::from(address).into();
    let now = SystemTime::now().duration_since(SystemTime::UNIX_EPOCH)?;
    for when in [now, now + DAY * 30] {
        verifier.verify_server_cert(der, &[], &name, &[], UnixTime::since_unix_epoch(when))?;
    }
    Ok(())
}

/// HTTPS for this computer's names, through `names`, and for `address`, with a certificate and
/// key Boubou makes for it. Those are made once and kept, so a browser that was told to trust
/// the certificate keeps trusting it.
pub(super) fn identity(
    cache: &Path,
    address: Ipv4Addr,
    #[cfg(unix)] names: Option<Arc<names::Names>>,
) -> Result<Arc<ServerConfig>> {
    let folder = cache.join("serve").join(address.to_string());
    let own = Mutex::new(load_identity(&folder, address)?);
    let certificates = Certificates {
        folder,
        address,
        own,
        #[cfg(unix)]
        names,
    };
    let config = ServerConfig::builder()
        .with_no_client_auth()
        .with_cert_resolver(Arc::new(certificates));
    Ok(Arc::new(config))
}

fn load_identity(folder: &Path, address: Ipv4Addr) -> Result<Identity> {
    let path = folder.join(certificate_name(address));
    let key = folder.join("key.der");
    let _held = hold(folder)?;
    let der = if key.is_file()
        && let Ok(der) = certificate(&path, address)
        && current(&der, address).is_ok()
    {
        der
    } else {
        // Reuse the private key on renewal. An interrupted write cannot leave a
        // newly generated key paired with the previous certificate.
        let pair = if key.try_exists()? {
            rcgen::KeyPair::try_from(read_secret(&key)?.as_slice())?
        } else {
            let pair = rcgen::KeyPair::generate()?;
            publish(&key, &pair.serialize_der())?;
            pair
        };
        let mut request = rcgen::CertificateParams::new([address.to_string()])?;
        request.distinguished_name = rcgen::DistinguishedName::new();
        request
            .distinguished_name
            .push(rcgen::DnType::CommonName, "Boubou");
        request.not_before = (SystemTime::now() - DAY).into();
        request.not_after = (SystemTime::now() + DAY * (CERTIFICATE_DAYS - 1)).into();
        request.extended_key_usages = vec![rcgen::ExtendedKeyUsagePurpose::ServerAuth];
        let made = request.self_signed(&pair)?;
        if address.is_loopback() {
            publish(&path, made.pem().as_bytes())?;
        } else {
            publish(&path, made.der())?;
        }
        made.der().clone()
    };
    let key = PrivatePkcs8KeyDer::from(read_secret(&key)?);
    let builder = ServerConfig::builder();
    // Checks that the stored key belongs to the stored certificate.
    let own = CertifiedKey::from_der(vec![der], key.into(), builder.crypto_provider())?;
    Ok(Identity {
        key: Arc::new(own),
        checked: Instant::now(),
    })
}
