//! Dials a helper over iroh the way a phone away from home would, from nothing but the library, and times it.
//!
//! It reads the helper's device file (`connection.remote`: endpoint ID and relays) and `connect.json` from the
//! library's `.photoflock`, enrols, then fetches `/v1/info`, the listing, a grid's worth of thumbnails (one request
//! of up to 200, and the same split over 4 streams) and the largest original, for a few rounds.
//!
//! ```text
//! cargo run --release -p photoflock-server --example remote_probe -- --library LIB/.photoflock --mode relay
//!   --mode auto     dial through the relays only; iroh hole-punches to a direct path when it can (the real case)
//!   --mode relay    relay only: no IP transport on this side, so the relay carries everything
//!   --mode direct   no relay: --direct ADDRESS:PORT (the helper's UDP port) only
//!   --relay URL     dial through this relay instead of the ones the device file names
//!   --key-dir DIR   keep this device's iroh key in DIR (so a relay can know it); a new key each run otherwise
//!   --grid N        thumbnails per grid (default 200)   --rounds N (default 5)
//! ```

use flock_format::envelope::Envelope;
use flock_protocol::{connect_path, frame, paths, ConnectKey, Connection, EnrolRequest, Enrolled, Hello, ListingPage, Remote, ThumbnailsRequest};
use iroh::endpoint::{presets, Connection as Quic};
use iroh::{Endpoint, EndpointAddr, RelayMap, RelayMode, RelayUrl, TransportAddr};
#[path = "../tests/common/remote_client.rs"]
mod remote_client;
use remote_client::{exchange, Answer};
use std::path::PathBuf;
use std::time::{Duration, Instant};

struct Args {
    library: PathBuf,
    mode: String,
    direct: Vec<std::net::SocketAddr>,
    relay: Option<RelayUrl>,
    key_dir: Option<PathBuf>,
    grid: usize,
    rounds: usize,
}

fn args() -> Result<Args, String> {
    let mut args = Args { library: PathBuf::new(), mode: "auto".into(), direct: vec![], relay: None, key_dir: None, grid: 200, rounds: 5 };
    let mut given = std::env::args().skip(1);
    while let Some(arg) = given.next() {
        let mut value = || given.next().ok_or(format!("{arg} needs a value"));
        match arg.as_str() {
            "--library" => args.library = value()?.into(),
            "--mode" => args.mode = value()?,
            "--direct" => args.direct.push(value()?.parse().map_err(|e| format!("--direct: {e}"))?),
            "--relay" => args.relay = Some(value()?.parse().map_err(|e| format!("--relay: {e}"))?),
            "--key-dir" => args.key_dir = Some(value()?.into()),
            "--grid" => args.grid = value()?.parse().map_err(|_| "--grid: a number")?,
            "--rounds" => args.rounds = value()?.parse().map_err(|_| "--rounds: a number")?,
            other => return Err(format!("unknown argument {other}")),
        }
    }
    if !["auto", "relay", "direct"].contains(&args.mode.as_str()) {
        return Err("--mode auto, relay or direct".into());
    }
    Ok(args)
}

/// The first helper in the library that offers remote access, and its connect key.
fn find_helper(library: &std::path::Path) -> Result<(String, Remote, ConnectKey), String> {
    let devices = std::fs::read_dir(library.join("devices")).map_err(|e| format!("{}: {e}", library.display()))?;
    for entry in devices.flatten() {
        let Ok(envelope) = std::fs::read(entry.path()).map_err(|_| ()).and_then(|d| Envelope::decode(&d).map_err(|_| ())) else { continue };
        let Some(remote) = Connection::from_device(&envelope).and_then(|c| c.remote) else { continue };
        let key = std::fs::read(library.join(connect_path(&envelope.id))).map_err(|e| format!("connect.json: {e}"))?;
        return Ok((envelope.id.clone(), remote, ConnectKey::decode(&key).map_err(|e| e.to_string())?));
    }
    Err("no helper in this library offers remote access (PHOTOFLOCK_REMOTE=on)".into())
}

/// What carries the connection now: the selected path.
fn path_of(connection: &Quic) -> String {
    let paths = connection.paths();
    let selected = paths.iter().find(|p| p.is_selected());
    match selected {
        Some(p) if p.is_relay() => format!("relay ({:?})", p.remote_addr()),
        Some(p) => format!("direct ({:?})", p.remote_addr()),
        None => "none".into(),
    }
}

fn median(mut values: Vec<f64>) -> f64 {
    values.sort_by(|a, b| a.partial_cmp(b).unwrap());
    values.get(values.len() / 2).copied().unwrap_or(0.0)
}

fn ms(d: Duration) -> f64 {
    d.as_secs_f64() * 1000.0
}

async fn post(connection: &Quic, path: &str, token: &str, body: &[u8]) -> Result<Answer, String> {
    exchange(connection, "POST", path, Some(token), body, 64 << 20).await
}

#[tokio::main(flavor = "multi_thread", worker_threads = 2)]
async fn main() -> Result<(), String> {
    let args = args()?;
    let (helper, remote, key) = find_helper(&args.library)?;
    let relays: Vec<RelayUrl> = match &args.relay {
        Some(relay) => vec![relay.clone()],
        None => remote.relays.iter().filter_map(|r| r.parse().ok()).collect(),
    };
    eprintln!("helper {helper}: endpoint {} via {:?}, mode {}", remote.endpoint, relays, args.mode);

    let mut builder = Endpoint::builder(presets::Minimal);
    if let Some(folder) = &args.key_dir {
        std::fs::create_dir_all(folder).map_err(|e| e.to_string())?;
        builder = builder.secret_key(photoflock_server::remote::secret_key(folder)?);
    }
    builder = match args.mode.as_str() {
        "direct" => builder.relay_mode(RelayMode::Disabled),
        _ => {
            let map: RelayMap = relays.iter().cloned().collect();
            builder.relay_mode(RelayMode::Custom(map))
        }
    };
    if args.mode == "relay" {
        builder = builder.clear_ip_transports();
    }
    let started = Instant::now();
    let device = builder.bind().await.map_err(|e| format!("bind: {e}"))?;
    eprintln!("this device: endpoint {}", device.id());
    let mut addrs: Vec<TransportAddr> = Vec::new();
    if args.mode != "direct" {
        addrs.extend(relays.iter().cloned().map(TransportAddr::Relay));
    }
    addrs.extend(args.direct.iter().copied().map(TransportAddr::Ip));
    let address = EndpointAddr::from_parts(remote.endpoint.parse().map_err(|e| format!("endpoint: {e}"))?, addrs);
    let dialled = Instant::now();
    let connection = device.connect(address, remote.alpn.as_bytes()).await.map_err(|e| format!("connect: {e}"))?;
    println!(
        "connected in {:.0} ms (endpoint bound in {:.0} ms); key exchange {}; path: {}",
        ms(dialled.elapsed()),
        ms(dialled - started),
        flock_remote::key_exchange(&connection).unwrap_or_default(),
        path_of(&connection)
    );

    let hello = Hello::decode(&exchange(&connection, "GET", paths::HELLO, None, b"", 1 << 16).await?.body).map_err(|e| e.to_string())?;
    let enrol = EnrolRequest::new(&key, &hello.nonce, "remote-probe", "Remote probe").to_json().to_compact();
    let enrolled = exchange(&connection, "POST", paths::ENROL, None, enrol.as_bytes(), 1 << 16).await?;
    let token = Enrolled::decode(&enrolled.body).map_err(|e| format!("enrol ({}): {e}", enrolled.code))?.token;

    let listing = exchange(
        &connection,
        "GET",
        &format!("{}?limit=10000", paths::folder(flock_protocol::Folder::Archive, paths::FolderRoute::Listing)),
        Some(&token),
        b"",
        64 << 20,
    )
    .await?;
    let entries = ListingPage::decode(&listing.body).map_err(|e| e.to_string())?.entries;
    let digests: Vec<String> = entries.iter().take(args.grid).map(|e| e.sha256.clone()).collect();
    let largest = entries.iter().max_by_key(|e| e.size).map(|e| (e.path.clone(), e.size));
    println!("{} files listed ({} bytes of listing); grid of {}", entries.len(), listing.body.len(), digests.len());

    let (mut info_ms, mut grid_ttfb, mut grid_ms, mut grid_mbps, mut split_ms, mut original_mbps) = (vec![], vec![], vec![], vec![], vec![], vec![]);
    let mut grid_bytes = 0;
    for round in 0..args.rounds {
        let t = Instant::now();
        exchange(&connection, "GET", paths::INFO, Some(&token), b"", 1 << 16).await?;
        info_ms.push(ms(t.elapsed()));

        // One request for the grid, as the apps ask today.
        let asked = ThumbnailsRequest { digests: digests.clone() }.to_json().to_compact();
        let t = Instant::now();
        let grid = post(&connection, paths::THUMBNAILS, &token, asked.as_bytes()).await?;
        let took = t.elapsed();
        let items = frame::decode(&grid.body).map_err(|e| e.to_string())?;
        grid_bytes = grid.body.len();
        grid_ttfb.push(ms(grid.first_byte));
        grid_ms.push(ms(took));
        grid_mbps.push(grid.body.len() as f64 * 8.0 / took.as_secs_f64() / 1e6);

        // The same grid as 4 requests on 4 streams at once.
        let t = Instant::now();
        let chunks: Vec<String> =
            digests.chunks(digests.len().div_ceil(4).max(1)).map(|c| ThumbnailsRequest { digests: c.to_vec() }.to_json().to_compact()).collect();
        let mut streams = tokio::task::JoinSet::new();
        for chunk in chunks {
            let (connection, token) = (connection.clone(), token.clone());
            streams.spawn(async move { post(&connection, paths::THUMBNAILS, &token, chunk.as_bytes()).await });
        }
        while let Some(answer) = streams.join_next().await {
            if !answer.map_err(|e| e.to_string())?.is_ok_and(|a| a.code == 200) {
                return Err("a split grid request failed".into());
            }
        }
        split_ms.push(ms(t.elapsed()));

        if let Some((path, _)) = &largest {
            let target = format!("{}?path={}", paths::folder(flock_protocol::Folder::Archive, paths::FolderRoute::Original), encode(path));
            let t = Instant::now();
            let original = exchange(&connection, "GET", &target, Some(&token), b"", 1 << 30).await?;
            original_mbps.push(original.body.len() as f64 * 8.0 / t.elapsed().as_secs_f64() / 1e6);
        }
        println!(
            "round {}: info {:.1} ms; grid {} thumbnails ({} with one) {:.1} KB: first byte {:.1} ms, all {:.1} ms; split 4 ways {:.1} ms; original {:.1} Mbit/s; path {}",
            round + 1,
            info_ms[round],
            items.len(),
            items.iter().filter(|i| i.is_some()).count(),
            grid_bytes as f64 / 1024.0,
            grid_ttfb[round],
            grid_ms[round],
            split_ms[round],
            original_mbps.last().copied().unwrap_or(0.0),
            path_of(&connection)
        );
    }
    println!(
        "median: info {:.1} ms | grid {:.0} KB first byte {:.1} ms, all {:.1} ms ({:.0} Mbit/s) | split 4 ways {:.1} ms | original {} {:.0} Mbit/s | rtt {:?}",
        median(info_ms),
        grid_bytes as f64 / 1024.0,
        median(grid_ttfb),
        median(grid_ms),
        median(grid_mbps),
        median(split_ms),
        largest.map(|(_, size)| format!("{:.1} MB", size as f64 / 1e6)).unwrap_or_default(),
        median(original_mbps),
        connection.paths().iter().find(|p| p.is_selected()).map(|p| p.rtt()),
    );
    connection.close(0u32.into(), b"done");
    device.close().await;
    Ok(())
}

/// A query value, percent-encoded.
fn encode(text: &str) -> String {
    text.bytes()
        .map(|b| match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' | b'/' => (b as char).to_string(),
            _ => format!("%{b:02X}"),
        })
        .collect()
}
