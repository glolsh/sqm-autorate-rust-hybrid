extern crate core;

mod baseliner;
mod config;
mod netlink;
mod pinger;
mod pinger_icmp;
mod pinger_icmp_ts;
mod ratecontroller;
mod reflector_selector;
mod time;
mod util;

use crate::baseliner::{Baseliner, ReflectorStats};
use ::log::{debug, error, info, warn};
use env_logger::{Builder, Env, Target};
use std::collections::HashMap;
use std::net::IpAddr;
use std::str::FromStr;
use std::sync::atomic::Ordering;
use std::sync::mpsc::{RecvTimeoutError, channel};
use std::sync::{Arc, Mutex, RwLock};
use std::thread::sleep;
use std::time::{Duration, Instant};
use std::{process, thread};

use crate::config::{Config, MeasurementType};
use crate::netlink::{Netlink, NetlinkError};
use crate::pinger::{PingListener, PingSender, ReflectorState};
use crate::pinger_icmp::{PingerICMPEchoListener, PingerICMPEchoSender};
use crate::pinger_icmp_ts::{PingerICMPTimestampListener, PingerICMPTimestampSender};
use crate::ratecontroller::{Ratecontroller, StatsDirection};
use crate::reflector_selector::ReflectorSelector;

const VERSION: &str = env!("CARGO_PKG_VERSION");

pub static SHUTDOWN: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
extern "C" fn signal_handler(_: libc::c_int) {
    SHUTDOWN.store(true, Ordering::Relaxed);
}

fn sleep_interruptible(duration: Duration) -> bool {
    let deadline = Instant::now() + duration;
    let step = Duration::from_millis(100);
    loop {
        if SHUTDOWN.load(Ordering::Relaxed) {
            return true;
        }
        let now = Instant::now();
        if now >= deadline {
            return false;
        }
        sleep((deadline - now).min(step));
    }
}

fn restore_qdisc_rates(config: &Config) {
    for (name, ifname, base_rate) in [
        (
            "down_qdisc",
            config.download_interface.as_str(),
            config.download_base_kbits as u64,
        ),
        (
            "up_qdisc",
            config.upload_interface.as_str(),
            config.upload_base_kbits as u64,
        ),
    ] {
        match Netlink::qdisc_from_ifname(ifname) {
            Ok(qdisc) => {
                if let Err(e) = Netlink::set_qdisc_rate(qdisc, base_rate) {
                    error!("Failed to restore {}: {}", name, e);
                }
            }
            Err(NetlinkError::InterfaceNotFound(_) | NetlinkError::NoQdiscFound(_)) => {
                info!(
                    "Skipping restore of {}: interface or CAKE qdisc is no longer present",
                    name
                );
            }
            Err(e) => {
                error!("Failed to look up {} for restore: {}", name, e);
            }
        }
    }
}

fn main() -> anyhow::Result<()> {
    let config = Config::new()?;
    unsafe {
        libc::signal(libc::SIGINT, signal_handler as *const () as libc::sighandler_t);
        libc::signal(libc::SIGTERM, signal_handler as *const () as libc::sighandler_t);
    }
    Builder::from_env(Env::default().filter_or("SQMA_LOG_LEVEL", "info"))
        .target(Target::Stdout)
        .format_target(false)
        .format_timestamp_secs()
        .init();

    info!("Starting sqm-autorate version {}", VERSION);

    let mut reflectors = config.load_reflectors()?;
    let start_t = Instant::now();

    // The identifier field in ICMP is only 2 bytes
    // so take the last 2 bytes of the PID as the ID
    let id = (process::id() & 0xFFFF) as u16;

    // Create data structures shared by different threads
    let owd_baseline = Arc::new(Mutex::new(HashMap::<IpAddr, ReflectorStats>::new()));
    let owd_recent = Arc::new(Mutex::new(HashMap::<IpAddr, ReflectorStats>::new()));
    let reflector_peers_lock = Arc::new(RwLock::new(Vec::<IpAddr>::new()));
    let mut reflector_pool = Vec::<IpAddr>::new();
    let reflector_state = Arc::new(RwLock::new(HashMap::<IpAddr, ReflectorState>::new()));

    if reflectors.is_empty() {
        let default_reflectors = [
            IpAddr::from_str("9.9.9.9")?,
            IpAddr::from_str("8.238.120.14")?,
            IpAddr::from_str("74.82.42.42")?,
            IpAddr::from_str("194.242.2.2")?,
            IpAddr::from_str("208.67.222.222")?,
            IpAddr::from_str("94.140.14.14")?,
        ];
        reflectors.extend_from_slice(&default_reflectors);
    }

    let reflector_pool_size = reflectors.len();

    {
        let mut peers = reflector_peers_lock.write().unwrap();
        let num_to_take = std::cmp::min(config.num_reflectors as usize, reflectors.len());
        for i in 0..num_to_take {
            peers.push(reflectors[i]);
        }
    }

    reflector_pool.append(reflectors.as_mut());

    use std::io::Write;
    warn!("=== SQM Autorate Configuration ===");
    warn!("Interfaces: DL {} / UL {}", config.download_interface, config.upload_interface);
    let dl_base_str = if config.download_base_kbits == 10_000_000.0 { "Unlimited".to_string() } else { format!("{} Kbps", config.download_base_kbits) };
    let ul_base_str = if config.upload_base_kbits == 10_000_000.0 { "Unlimited".to_string() } else { format!("{} Kbps", config.upload_base_kbits) };
    warn!("Base Rates: DL {} / UL {}", dl_base_str, ul_base_str);
    warn!("Delay Thresholds: DL {}ms / UL {}ms", config.download_delay_ms, config.upload_delay_ms);
    let peers_str: Vec<String> = reflector_peers_lock.read().unwrap().iter().map(|ip| ip.to_string()).collect();
    warn!("Active Reflectors: {}", peers_str.join(", "));
    warn!("==================================");
    let _ = std::io::stdout().flush();

    let (baseliner_stats_sender, baseliner_stats_receiver) = channel();
    let (reselect_sender, reselect_receiver) = channel();

    let (mut pinger_receiver, mut pinger_sender) = match config.measurement_type {
        MeasurementType::Icmp => (
            Box::new(PingerICMPEchoListener {}) as Box<dyn PingListener + Send>,
            Box::new(PingerICMPEchoSender {}) as Box<dyn PingSender + Send>,
        ),
        MeasurementType::IcmpTimestamps => (
            Box::new(PingerICMPTimestampListener {
                state: reflector_state.clone(),
            }) as Box<dyn PingListener + Send>,
            Box::new(PingerICMPTimestampSender {
                state: reflector_state.clone(),
            }) as Box<dyn PingSender + Send>,
        ),
        MeasurementType::Ntp | MeasurementType::TcpTimestamps => {
            todo!()
        }
    };

    let baseliner = Baseliner {
        config: config.clone(),
        owd_baseline: owd_baseline.clone(),
        owd_recent: owd_recent.clone(),
        reselect_trigger: reselect_sender.clone(),
        start_time: start_t,
        stats_receiver: baseliner_stats_receiver,
    };

    let down_qdisc = Netlink::qdisc_from_ifname(config.download_interface.as_str())?;
    let up_qdisc = Netlink::qdisc_from_ifname(config.upload_interface.as_str())?;

    /* Set initial TC values to minimum
     * so there should be no initial bufferbloat to
     * fool the baseliner
     */
    info!(
        "Setting shaper rates to minimum (D/L): {} / {}",
        config.download_min_kbits, config.upload_min_kbits
    );
    Netlink::set_qdisc_rate(down_qdisc, config.download_min_kbits as u64)?;
    Netlink::set_qdisc_rate(up_qdisc, config.upload_min_kbits as u64)?;

    // Sleep for a few seconds to give the shaper a chance
    // to control the queue if load is heavy
    let settle_sleep_time = Duration::new(2, 0);
    info!(
        "Sleeping for {} to give the shaper a chance to get in control if there's bloat",
        settle_sleep_time.as_secs_f64()
    );
    if sleep_interruptible(settle_sleep_time) {
        info!("Graceful shutdown initiated...");
        restore_qdisc_rates(&config);
        return Ok(());
    }

    let (error_tx, error_rx) = channel::<anyhow::Error>();

    let err_tx = error_tx.clone();
    let reflector_peers_lock_clone = reflector_peers_lock.clone();
    thread::Builder::new().name("receiver".to_string()).spawn(
        move || {
            if let Err(e) = pinger_receiver.listen(
                id,
                config.measurement_type,
                reflector_peers_lock_clone,
                baseliner_stats_sender,
            ) {
                let _ = err_tx.send(e);
            }
        },
    )?;

    let err_tx = error_tx.clone();
    thread::Builder::new()
        .name("baseliner".to_string())
        .spawn(move || {
            if let Err(e) = baseliner.run() {
                let _ = err_tx.send(e);
            }
        })?;

    let err_tx = error_tx.clone();
    let reflector_peers_lock_clone = reflector_peers_lock.clone();
    thread::Builder::new().name("sender".to_string()).spawn(
        move || {
            if let Err(e) = pinger_sender.send(
                id,
                config.measurement_type,
                reflector_peers_lock_clone,
                config.tick_interval,
            ) {
                let _ = err_tx.send(e);
            }
        },
    )?;

    if reflector_pool_size > config.num_reflectors as usize {
        let reflector_selector = ReflectorSelector {
            config: config.clone(),
            owd_recent: owd_recent.clone(),
            reflector_peers_lock: reflector_peers_lock.clone(),
            reflector_pool,
            trigger_channel: reselect_receiver,
        };
        let err_tx = error_tx.clone();
        thread::Builder::new()
            .name("reselection".to_string())
            .spawn(move || {
                if let Err(e) = reflector_selector.run() {
                    let _ = err_tx.send(e);
                }
            })?;
    }

    // Sleep 10 seconds before we start adjusting speeds
    if sleep_interruptible(Duration::new(10, 0)) {
        info!("Graceful shutdown initiated...");
        restore_qdisc_rates(&config);
        return Ok(());
    }

    let dl_direction = if config.download_interface.starts_with("ifb")
        || config.download_interface.starts_with("veth")
    {
        StatsDirection::TX
    } else {
        StatsDirection::RX
    };
    let ul_direction = if config.upload_interface.starts_with("ifb")
        || config.upload_interface.starts_with("veth")
    {
        StatsDirection::RX
    } else {
        StatsDirection::TX
    };

    let mut ratecontroller = Ratecontroller::new(
        config.clone(),
        owd_baseline,
        owd_recent,
        reflector_peers_lock,
        reselect_sender,
        dl_direction,
        ul_direction,
    )?;

    debug!(
        "Download direction: {}:{:?}",
        config.download_interface, dl_direction
    );

    debug!(
        "Upload direction: {}:{:?}",
        config.upload_interface, ul_direction
    );

    let err_tx = error_tx.clone();
    let ratecontroller_handle = thread::Builder::new()
        .name("ratecontroller".to_string())
        .spawn(move || {
            if let Err(e) = ratecontroller.run() {
                let _ = err_tx.send(e);
            }
        })?;

    // Drop original sender so recv() unblocks if all threads exit cleanly
    drop(error_tx);

    // Wait for first error
    let mut thread_err = None;
    loop {
        match error_rx.recv_timeout(Duration::from_millis(500)) {
            Ok(e) => {
                error!("Thread exited with error: {}", e);
                thread_err = Some(e);
                break;
            }
            Err(RecvTimeoutError::Timeout) => {
                if SHUTDOWN.load(Ordering::Relaxed) {
                    break;
                }
            }
            Err(RecvTimeoutError::Disconnected) => break,
        }
    }

    SHUTDOWN.store(true, Ordering::Relaxed);
    info!("Graceful shutdown initiated...");
    let _ = ratecontroller_handle.join();
    restore_qdisc_rates(&config);

    if let Some(e) = thread_err {
        return Err(e);
    }
    Ok(())
}
