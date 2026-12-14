use super::*;
use clap::{Args, Parser, Subcommand};
use control::Action;
use fs2::FileExt;
use serde::{Deserialize, Serialize};
use std::{fs, io::Write, path::Path};

#[derive(Parser)]
#[command(
    name = "ptvr",
    version,
    about = "Pepper Tube VR • public live video lab"
)]
struct Cli {
    #[arg(long, global = true, env = "PTVR_HOME")]
    home: Option<PathBuf>,
    #[arg(long, global = true)]
    json: bool,
    #[command(subcommand)]
    cmd: Cmd,
}
#[derive(Subcommand)]
enum Cmd {
    Node {
        #[command(subcommand)]
        cmd: NodeCmd,
    },
    Status,
    Devices,
    Doctor,
    Wallet {
        #[command(subcommand)]
        cmd: Wallet,
    },
    Peers {
        #[command(subcommand)]
        cmd: Peers,
    },
    Relay {
        #[command(subcommand)]
        cmd: Relay,
    },
    Stream {
        #[command(subcommand)]
        cmd: Stream,
    },
    Search {
        /// Include cached recent still images from publishers.
        #[arg(long)]
        thumbnails: bool,
        /// Desktop cache index of stream IDs and frame timestamps.
        #[arg(long, hide = true, default_value = "{}")]
        known_previews: String,
        #[arg(default_value = "")]
        q: String,
        #[arg(long, default_value = "")]
        tag: String,
        #[arg(long,value_parser=capture::projection)]
        projection: Option<u16>,
    },
    /// Start playback in Pepper Tube VR on this computer.
    Watch {
        id: String,
        /// Maximum session spend. Use 0B to require a free LAN path.
        #[arg(long,value_parser=bytes)]
        max_spend: u64,
        #[arg(long)]
        yes: bool,
        // Preserve the old local adapter for automation and mixed-version desktops.
        #[arg(long, hide = true, value_parser = ["url"])]
        player: Option<String>,
    },
    #[command(hide = true)]
    Playback,
    Close {
        #[arg(long, hide = true)]
        session: Option<String>,
    },
}
#[derive(Subcommand)]
enum NodeCmd {
    Run(Config),
    Stop {
        /// Leave the node running if a relay, capture or player still needs it.
        #[arg(long)]
        if_idle: bool,
    },
}
#[derive(Subcommand)]
enum Wallet {
    Create,
    /// Raise the lifetime amount of earnings moved to another device at this publisher.
    Allocate {
        #[arg(long)]
        publisher: String,
        #[arg(long)]
        to: String,
        #[arg(long,value_parser=bytes)]
        total: u64,
        #[arg(long)]
        yes: bool,
    },
    Balance {
        #[arg(long)]
        publisher: Option<String>,
    },
    Nickname {
        name: String,
    },
}
#[derive(Subcommand)]
enum Relay {
    Stats,
    Pause,
    Resume,
    Limits {
        #[arg(long,value_parser=rate)]
        upload: Option<u64>,
        #[arg(long,value_parser=bytes)]
        monthly: Option<u64>,
    },
}
#[derive(Subcommand)]
enum Peers {
    List,
    Add {
        addr: String,
    },
    /// Measure a connected device with a short upload and download. Prefer LAN.
    SpeedTest {
        #[arg(long)]
        peer: Option<String>,
        #[arg(long)]
        lan_only: bool,
    },
}
#[derive(Subcommand)]
enum Stream {
    List,
    /// Export the current signed public announcement for independent verification.
    Manifest {
        id: String,
    },
    Start(Box<capture::Start>),
    Stop {
        /// Stop only if the same public broadcast is still running.
        #[arg(long)]
        capture: Option<String>,
    },
}
#[derive(Args, Default)]
pub struct Config {
    /// Initialize a node identity if this directory has none.
    #[arg(long)]
    pub init: bool,
    #[arg(long)]
    pub relay: bool,
    /// Opt in to LAN service discovery.
    #[arg(long)]
    pub lan: bool,
    #[arg(long, default_value = "/ip4/127.0.0.1/udp/0/quic-v1")]
    pub listen: String,
    #[arg(long = "peer")]
    pub peers: Vec<String>,
    #[arg(long,default_value="50Mbps",value_parser=rate)]
    pub upload_limit: u64,
    #[arg(long,default_value="500GB",value_parser=bytes)]
    pub monthly_limit: u64,
    /// Simulate an internet route on loopback for accounting tests.
    #[arg(long, hide = true)]
    pub meter_loopback: bool,
    /// Starting allowance for a new profile. Test credits have no monetary value.
    #[arg(long,default_value="1GB",value_parser=bytes)]
    pub test_credit: u64,
}
fn amount(s: &str, units: &[(&str, u64)]) -> Result<u64, String> {
    let n = s.bytes().take_while(u8::is_ascii_digit).count();
    let (digits, suffix) = s.split_at(n);
    let scale = units
        .iter()
        .find(|(name, _)| *name == suffix)
        .ok_or("invalid unit")?
        .1;
    digits
        .parse::<u64>()
        .ok()
        .and_then(|v| v.checked_mul(scale))
        .filter(|v| *v <= 1_000_000_000_000_000)
        .ok_or("invalid amount".into())
}
fn bytes(s: &str) -> Result<u64, String> {
    amount(
        s,
        &[
            ("B", 1),
            ("", 1),
            ("KB", 1000),
            ("MB", 1000000),
            ("GB", 1000000000),
            ("TB", 1000000000000),
        ],
    )
}
fn rate(s: &str) -> Result<u64, String> {
    let v = amount(s, &[("Kbps", 125), ("Mbps", 125000), ("Gbps", 125000000)])?;
    if v == 0 {
        Err("rate must be positive".into())
    } else {
        Ok(v)
    }
}
fn profile_dir(app: &str) -> Result<PathBuf> {
    Ok(directories::ProjectDirs::from("live", "ptvr", app)
        .context("set PTVR_HOME")?
        .data_local_dir()
        .to_owned())
}

fn default_profile(current: PathBuf, previous: PathBuf) -> Result<PathBuf> {
    // An upgrade must use the existing wallet, database and process lock as
    // a unit. Never move a running node's files or copy a private key.
    if !current.join("identity.key").try_exists()? && previous.join("identity.key").try_exists()? {
        return Ok(previous);
    }
    Ok(current)
}

fn home() -> Result<PathBuf> {
    default_profile(profile_dir("PepperTubeVR")?, profile_dir("PeerTubeVR")?)
}

#[test]
fn default_profile_keeps_existing_wallet_and_prefers_an_initialized_new_profile() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let current = tmp.path().join("current");
    let previous = tmp.path().join("previous");
    let resolve = || default_profile(current.clone(), previous.clone());
    assert_eq!(resolve()?, current);
    let wallet = key(&previous, true)?.public().to_peer_id();
    fs::create_dir(&current)?;
    assert_eq!(resolve()?, previous);
    assert_eq!(key(&resolve()?, true)?.public().to_peer_id(), wallet);
    assert!(!current.join("identity.key").exists());
    key(&current, true)?;
    assert_eq!(resolve()?, current);
    Ok(())
}
fn save(dir: &Path, name: &str, data: &[u8], overwrite: bool) -> Result<()> {
    let mut file = tempfile::NamedTempFile::new_in(dir)?;
    file.write_all(data)?;
    file.as_file().sync_all()?;
    if overwrite {
        file.persist(dir.join(name))?;
    } else {
        file.persist_noclobber(dir.join(name))?;
    }
    Ok(())
}
fn key(dir: &Path, init: bool) -> Result<Keypair> {
    let path = dir.join("identity.key");
    if init && !path.exists() {
        let mut dirs = fs::DirBuilder::new();
        dirs.recursive(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::DirBuilderExt;
            dirs.mode(0o700);
        }
        dirs.create(dir)?;
        save(
            dir,
            "identity.key",
            &Keypair::generate_ed25519().to_protobuf_encoding()?,
            false,
        )?;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if let Ok(meta) = fs::symlink_metadata(&path) {
            ensure!(
                meta.is_file() && meta.permissions().mode() & 0o077 == 0,
                "identity.key must be a private regular file (0600)"
            );
        }
    }
    Ok(Keypair::from_protobuf_encoding(
        &fs::read(path).context("run ptvr wallet create first")?,
    )?)
}
#[derive(Serialize, Deserialize)]
struct Api {
    port: u16,
    token: String,
}
struct Guard(PathBuf);
impl Drop for Guard {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.0);
    }
}

pub async fn run(dir: PathBuf, cfg: Config) -> Result<()> {
    let identity = key(&dir, cfg.init)?;
    let lock = fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(dir.join("lock"))?;
    lock.try_lock_exclusive()
        .context("this profile is already running")?;
    let me = identity.public().to_peer_id();
    let db = Store::open(&dir)?;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let port = listener.local_addr()?.port();
    let (net, rx) = mpsc::channel(64);
    let api_token = token();
    let state = State {
        relay: cfg.relay,
        meter_loopback: cfg.meter_loopback,
        up_limit: cfg.upload_limit,
        month_limit: cfg.monthly_limit,
        ..Default::default()
    };
    let node = Arc::new(Engine {
        me,
        key: identity,
        db: Mutex::new(db),
        state: Mutex::new(state),
        net,
        api_token: api_token.clone(),
        port,
        home: dir.clone(),
        trial: cfg.test_credit,
        buying: Default::default(),
        pulls: Default::default(),
        slots: Arc::new(Semaphore::new(12)),
        preview_slots: Arc::new(Semaphore::new(4)),
        stop: Default::default(),
    });
    let listen = cfg.listen.parse()?;
    let mut addresses = cfg.peers;
    if cfg.lan {
        for address in node.db().seeds()? {
            if !addresses.contains(&address) && addresses.len() < 64 {
                addresses.push(address);
            }
        }
    }
    let seeds = addresses
        .into_iter()
        .map(|s| s.parse())
        .collect::<Result<Vec<_>, _>>()?;
    save(
        &dir,
        "api.json",
        &serde_json::to_vec(&Api {
            port,
            token: api_token,
        })?,
        true,
    )?;
    let _guard = Guard(dir.join("api.json"));
    eprintln!("Pepper Tube VR lab   {me}   Local trial accounting only");
    let res = tokio::select! {
     res=mesh::run(node.clone(),rx,listen,seeds,cfg.lan)=>res,
     res=control::server(node.clone(),listener)=>res,
     _=tokio::signal::ctrl_c()=>Ok(()),
     _=node.stop.notified()=>Ok(()),
    };
    node.stop_capture(None).await?;
    res
}
pub fn request(dir: &Path, act: &Action) -> Result<Value> {
    let api: Api =
        serde_json::from_slice(&fs::read(dir.join("api.json")).context("node not running")?)?;
    let res = reqwest::blocking::Client::builder()
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .timeout(Duration::from_secs(14))
        .build()?
        .post(format!("http://127.0.0.1:{}/api", api.port))
        .bearer_auth(api.token)
        .json(act)
        .send()
        .context("cannot contact local node")?;
    let value: Value = res.json()?;
    if let Some(err) = value.get("error") {
        bail!("{err}")
    }
    Ok(value)
}
fn invoke(c: Cli) -> Result<Value> {
    let dir = if let Some(d) = c.home { d } else { home()? };
    let act = match c.cmd {
        Cmd::Doctor => {
            return Ok(
                json!({"home":dir,"ffmpeg":std::process::Command::new("ffmpeg").arg("-version").output().is_ok_and(|o|o.status.success()),"running":request(&dir,&Action::Status).is_ok()}),
            );
        }
        Cmd::Node {
            cmd: NodeCmd::Run(cfg),
        } => {
            tokio::runtime::Builder::new_multi_thread()
                .worker_threads(3)
                .enable_all()
                .build()?
                .block_on(run(dir, cfg))?;
            return Ok(Value::Null);
        }
        Cmd::Node {
            cmd: NodeCmd::Stop { if_idle },
        } => Action::Shutdown { if_idle },
        Cmd::Devices => return capture::devices(),
        Cmd::Status | Cmd::Peers { cmd: Peers::List } | Cmd::Relay { cmd: Relay::Stats } => {
            Action::Status
        }
        Cmd::Peers {
            cmd: Peers::Add { addr },
        } => Action::Add { addr },
        Cmd::Peers {
            cmd: Peers::SpeedTest { peer, lan_only },
        } => Action::SpeedTest { peer, lan_only },
        Cmd::Wallet {
            cmd: Wallet::Create,
        } => return Ok(json!({"wallet":key(&dir,true)?.public().to_peer_id().to_string()})),
        Cmd::Wallet {
            cmd: Wallet::Nickname { name },
        } => Action::Nick { name },
        Cmd::Wallet {
            cmd: Wallet::Balance { publisher },
        } => Action::Balance { peer: publisher },
        Cmd::Wallet {
            cmd:
                Wallet::Allocate {
                    publisher,
                    to,
                    total,
                    yes,
                },
        } => {
            ensure!(
                yes,
                "supply --yes to raise the cumulative allocation for this wallet"
            );
            Action::Allocate {
                publisher,
                to,
                total,
            }
        }
        Cmd::Relay { cmd: Relay::Pause } => Action::Relay { enabled: false },
        Cmd::Relay { cmd: Relay::Resume } => Action::Relay { enabled: true },
        Cmd::Relay {
            cmd: Relay::Limits { upload, monthly },
        } => Action::Limits { upload, monthly },
        Cmd::Stream {
            cmd: Stream::Start(mut source),
        } => {
            if let Some(file) = source.file.as_mut() {
                *file = file.canonicalize()?;
            }
            source.resolve_format(|| {
                let status = request(&dir, &Action::Status)?;
                ensure!(status["capture"] == false, "already broadcasting");
                Ok(())
            })?;
            Action::Start { source: *source }
        }
        Cmd::Stream {
            cmd: Stream::Stop { capture },
        } => Action::Stop { capture },
        Cmd::Stream {
            cmd: Stream::Manifest { id },
        } => Action::Manifest { id },
        Cmd::Stream { cmd: Stream::List } => Action::Search {
            q: String::new(),
            tag: String::new(),
            projection: None,
            thumbnails: false,
            known_previews: Default::default(),
        },
        Cmd::Search {
            q,
            tag,
            projection,
            thumbnails,
            known_previews,
        } => Action::Search {
            q,
            tag,
            projection,
            thumbnails,
            known_previews: serde_json::from_str(&known_previews)?,
        },
        Cmd::Close { session } => Action::Close { session },
        Cmd::Playback => Action::Playback,
        Cmd::Watch {
            id,
            max_spend,
            yes,
            player: _,
        } => {
            ensure!(
                yes,
                "supply --yes to spend up to your stated limit in test bytes"
            );
            let info = request(&dir, &Action::Watch { id, max: max_spend })?;
            if c.json {
                return Ok(info);
            }
            return Ok(
                json!({"playing":info["id"],"message":"Open Pepper Tube VR on this computer to watch."}),
            );
        }
    };
    request(&dir, &act)
}
pub fn main_cli(alias: bool) {
    let c = if alias {
        Cli::parse_from(
            ["ptvr", "node", "run", "--relay"]
                .map(std::ffi::OsString::from)
                .into_iter()
                .chain(std::env::args_os().skip(1)),
        )
    } else {
        Cli::parse()
    };
    let compact = c.json;
    match invoke(c) {
        Ok(v) if !v.is_null() => {
            if compact {
                println!("{v}")
            } else {
                println!("{v:#}")
            }
        }
        Ok(_) => {}
        Err(e) => {
            eprintln!("ptvr: {e:#}");
            std::process::exit(1)
        }
    }
}
