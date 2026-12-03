use crate::netlink::{Netlink, NetlinkError, Qdisc};
use crate::time::Time;
use crate::util::{MutexExt, RwLockExt};
use crate::{Config, ReflectorStats, SHUTDOWN};
use log::{debug, info, warn};
use rustix::thread::ClockId;
use std::collections::HashMap;
use std::fs::File;
use std::io::Write;
use std::net::IpAddr;
use std::sync::atomic::Ordering;
use std::sync::mpsc::Sender;
use std::sync::{Arc, Mutex, RwLock};
use std::thread::sleep;
use std::time::{Duration, Instant};
use thiserror::Error;

const BYTES_TO_KBITS: f64 = 8.0 / 1000.0;

#[derive(Copy, Clone, Debug, PartialEq)]
enum Direction {
    Down,
    Up,
}

#[derive(Debug, Error)]
pub enum RatecontrolError {
    #[error("Netlink error")]
    Netlink(#[from] NetlinkError),
}

#[derive(Copy, Clone, Debug)]
pub enum StatsDirection {
    RX,
    TX,
}

fn get_interface_stats(
    config: &Config,
    down_direction: StatsDirection,
    up_direction: StatsDirection,
) -> Result<(i128, i128), RatecontrolError> {
    let (down_rx, down_tx) = Netlink::get_interface_stats(config.download_interface.as_str())?;
    let (up_rx, up_tx) = Netlink::get_interface_stats(config.upload_interface.as_str())?;

    let rx_bytes = match down_direction {
        StatsDirection::RX => down_rx,
        StatsDirection::TX => down_tx,
    };

    let tx_bytes = match up_direction {
        StatsDirection::RX => up_rx,
        StatsDirection::TX => up_tx,
    };

    Ok((rx_bytes.into(), tx_bytes.into()))
}

fn sleep_or_shutdown(duration: Duration) -> bool {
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

#[derive(Clone, Debug)]
struct State {
    current_bytes: i128,
    current_rate: f64,
    delta_stat: f64,
    deltas: Vec<f64>,
    qdisc: Qdisc,
    load: f64,
    next_rate: f64,
    previous_bytes: i128,
    prev_t: Instant,
    utilisation: f64,
    cooldown_until: Option<Instant>,
    congestion_ceiling: f64,
    status: String,
    needs_qdisc_refresh: bool,
}

impl State {
    fn new(qdisc: Qdisc, previous_bytes: i128) -> Self {
        State {
            current_bytes: 0,
            current_rate: 0.0,
            delta_stat: 0.0,
            deltas: Vec::new(),
            load: 0.0,
            next_rate: 0.0,
            qdisc,
            previous_bytes,
            prev_t: Instant::now(),
            utilisation: 0.0,
            cooldown_until: None,
            congestion_ceiling: 0.0,
            status: "INIT".to_string(),
            needs_qdisc_refresh: false,
        }
    }
}

pub struct Ratecontroller {
    config: Config,
    down_direction: StatsDirection,
    owd_baseline: Arc<Mutex<HashMap<IpAddr, ReflectorStats>>>,
    owd_recent: Arc<Mutex<HashMap<IpAddr, ReflectorStats>>>,
    reflectors_lock: Arc<RwLock<Vec<IpAddr>>>,
    reselect_trigger: Sender<bool>,
    state_dl: State,
    state_ul: State,
    up_direction: StatsDirection,
    last_reselect_time: Instant,
    is_offline: bool,
}

impl Ratecontroller {
    fn calculate_rate(&mut self, direction: Direction) -> anyhow::Result<()> {
        let (delay_ms, min_rate, max_rate, state) = if direction == Direction::Down {
            (
                self.config.download_delay_ms,
                self.config.download_min_kbits,
                self.config.download_max_kbits,
                &mut self.state_dl,
            )
        } else {
            (
                self.config.upload_delay_ms,
                self.config.upload_min_kbits,
                self.config.upload_max_kbits,
                &mut self.state_ul,
            )
        };

        let now_t = Instant::now();
        let dur_secs = now_t.duration_since(state.prev_t).as_secs_f64();

        if !state.deltas.is_empty() {
            state.next_rate = state.current_rate;
            state.status = "HOLD".to_string();

            state.delta_stat = if state.deltas.len() >= 3 {
                state.deltas[2]
            } else {
                state.deltas[0]
            };

            debug!(
                "Sorted {:?} deltas: {:?} | Selected: {}",
                direction, state.deltas, state.delta_stat
            );

            let delta_bytes = state.current_bytes - state.previous_bytes;
            if state.delta_stat > 0.0 && delta_bytes >= 0 && dur_secs > 0.0 {
                state.utilisation = BYTES_TO_KBITS * (delta_bytes as f64) / dur_secs;
                state.load = state.utilisation / state.current_rate;

                debug!(
                    "direction: {:?} | util: {:.2} Kbps | load: {:.4}",
                    direction, state.utilisation, state.load
                );

                let in_cooldown = match state.cooldown_until {
                    Some(time) => now_t < time,
                    None => false,
                };

                if in_cooldown {
                    state.status = "COOLDOWN".to_string();
                    state.next_rate = state.current_rate;
                } else if state.delta_stat > delay_ms {
                    state.status = "CONGESTION".to_string();

                    // Protect against idle lag spikes: never calculate the drop from a base lower than 50% of the current limit
                    let effective_baseline = state.utilisation.max(state.current_rate * 0.5);
                    // A congestion event must never raise the limit (utilisation can briefly exceed it)
                    state.next_rate = (effective_baseline * self.config.decrease_multiplier)
                        .min(state.current_rate);

                    state.congestion_ceiling = state.utilisation;
                    state.cooldown_until = Some(now_t + Duration::from_secs_f64(self.config.cooldown_secs));
                } else if state.delta_stat <= delay_ms && state.load > self.config.high_load_level {
                    state.status = "PROBING".to_string();

                    // Additive increase
                    state.next_rate = state.current_rate + self.config.increase_step_kbits;

                    // Optional guard: if approaching ceiling, could reduce step size,
                    // but standard AIMD continues adding until next drop.
                } else {
                    state.status = "HOLD".to_string();
                    state.next_rate = state.current_rate;
                }
            }
        }

        if max_rate > 0.0 {
            state.next_rate = state.next_rate.min(max_rate);
        }

        state.next_rate = state.next_rate.max(min_rate).floor();
        state.previous_bytes = state.current_bytes;
        state.prev_t = now_t;

        Ok(())
    }

    fn update_deltas(&mut self) -> anyhow::Result<()> {
        let state_dl = &mut self.state_dl;
        let state_ul = &mut self.state_ul;

        state_dl.deltas.clear();
        state_ul.deltas.clear();

        let now_t = Instant::now();
        let owd_baseline = self.owd_baseline.lock_anyhow()?;
        let owd_recent = self.owd_recent.lock_anyhow()?;
        let reflectors = self.reflectors_lock.read_anyhow()?;

        for reflector in reflectors.iter() {
            // only consider this data if it's less than 2 * tick_duration seconds old
            if owd_baseline.contains_key(reflector)
                && owd_recent.contains_key(reflector)
                && now_t
                    .duration_since(owd_recent[reflector].last_receive_time_s)
                    .as_secs_f64()
                    < self.config.tick_interval * 2.0
            {
                state_dl
                    .deltas
                    .push(owd_recent[reflector].down_ewma - owd_baseline[reflector].down_ewma);
                state_ul
                    .deltas
                    .push(owd_recent[reflector].up_ewma - owd_baseline[reflector].up_ewma);

                debug!(
                    "Reflector: {} down_delay: {} up_delay: {}",
                    reflector,
                    state_dl.deltas.last().unwrap(),
                    state_ul.deltas.last().unwrap()
                );
            }
        }

        // sort owd's lowest to highest
        state_dl.deltas.sort_by(|a, b| a.total_cmp(b));
        state_ul.deltas.sort_by(|a, b| a.total_cmp(b));

        let required_deltas = std::cmp::min(3, reflectors.len());
        if state_dl.deltas.len() < required_deltas || state_ul.deltas.len() < required_deltas {
            // trigger reselection
            if now_t.duration_since(self.last_reselect_time).as_secs() >= 60 {
                warn!("Not enough delta values (required: {}), triggering reselection", required_deltas);
                let _ = self.reselect_trigger.send(true);
                self.last_reselect_time = now_t;
            }
        }

        Ok(())
    }

    pub fn new(
        config: Config,
        owd_baseline: Arc<Mutex<HashMap<IpAddr, ReflectorStats>>>,
        owd_recent: Arc<Mutex<HashMap<IpAddr, ReflectorStats>>>,
        reflectors_lock: Arc<RwLock<Vec<IpAddr>>>,
        reselect_trigger: Sender<bool>,
        down_direction: StatsDirection,
        up_direction: StatsDirection,
    ) -> anyhow::Result<Self> {
        let dl_qdisc = Netlink::qdisc_from_ifname(config.download_interface.as_str())?;
        let ul_qdisc = Netlink::qdisc_from_ifname(config.upload_interface.as_str())?;

        let (cur_rx, cur_tx) = get_interface_stats(&config, down_direction, up_direction)?;

        Ok(Self {
            config,
            down_direction,
            owd_baseline,
            owd_recent,
            reflectors_lock,
            reselect_trigger,
            state_dl: State::new(dl_qdisc, cur_rx),
            state_ul: State::new(ul_qdisc, cur_tx),
            up_direction,
            last_reselect_time: Instant::now() - Duration::from_secs(60),
            is_offline: false,
        })
    }

    /// Re-resolve the qdisc handle for a single direction and re-apply its current rate
    /// so recreated interfaces (such as ifb4*) stay synchronized with daemon state.
    fn refresh_qdisc(&mut self, direction: Direction) -> bool {
        let (name, ifname, state) = match direction {
            Direction::Down => (
                "download",
                self.config.download_interface.as_str(),
                &mut self.state_dl,
            ),
            Direction::Up => (
                "upload",
                self.config.upload_interface.as_str(),
                &mut self.state_ul,
            ),
        };

        match Netlink::qdisc_from_ifname(ifname) {
            Ok(new_qdisc) => {
                if new_qdisc.ifindex != state.qdisc.ifindex
                    || new_qdisc.parent != state.qdisc.parent
                {
                    info!(
                        "Rebound {} qdisc on {} (ifindex {} -> {})",
                        name, ifname, state.qdisc.ifindex, new_qdisc.ifindex
                    );
                }
                state.qdisc = new_qdisc;
                let rate = state.current_rate.round() as u64;
                match Netlink::set_qdisc_rate(state.qdisc, rate) {
                    Ok(()) => {
                        state.needs_qdisc_refresh = false;
                        true
                    }
                    Err(e) => {
                        warn!(
                            "Failed to reapply {} rate ({} kbit/s) after qdisc refresh: {}",
                            name, rate, e
                        );
                        false
                    }
                }
            }
            Err(e) => {
                warn!("Failed to refresh {} qdisc on {}: {}", name, ifname, e);
                false
            }
        }
    }

    /// Push `next_rate` to the qdiscs where it differs from `current_rate`.
    /// On Netlink failure, attempt to re-resolve the qdisc by interface name before retrying.
    fn apply_rates(&mut self) {
        for (name, ifname, state) in [
            (
                "download",
                self.config.download_interface.as_str(),
                &mut self.state_dl,
            ),
            (
                "upload",
                self.config.upload_interface.as_str(),
                &mut self.state_ul,
            ),
        ] {
            if state.needs_qdisc_refresh || state.next_rate == state.current_rate {
                continue;
            }
            let target_rate = state.next_rate as u64;
            match Netlink::set_qdisc_rate(state.qdisc, target_rate) {
                Ok(()) => state.current_rate = state.next_rate,
                Err(initial_err) => match Netlink::qdisc_from_ifname(ifname) {
                    Ok(new_qdisc) => {
                        if new_qdisc.ifindex != state.qdisc.ifindex
                            || new_qdisc.parent != state.qdisc.parent
                        {
                            info!(
                                "Rebound {} qdisc on {} (ifindex {} -> {})",
                                name, ifname, state.qdisc.ifindex, new_qdisc.ifindex
                            );
                        }
                        state.qdisc = new_qdisc;
                        match Netlink::set_qdisc_rate(state.qdisc, target_rate) {
                            Ok(()) => state.current_rate = state.next_rate,
                            Err(e) => {
                                state.needs_qdisc_refresh = true;
                                warn!(
                                    "Failed to set {} rate to {} kbit/s after qdisc refresh: {}",
                                    name, state.next_rate, e
                                );
                            }
                        }
                    }
                    Err(e) => {
                        state.needs_qdisc_refresh = true;
                        warn!(
                            "Failed to set {} rate to {} kbit/s: {} (qdisc lookup failed: {})",
                            name, state.next_rate, initial_err, e
                        );
                    }
                },
            }
        }
    }

    pub fn run(&mut self) -> anyhow::Result<()> {
        let sleep_time = Duration::from_secs_f64(self.config.min_change_interval);

        let mut lastchg_t = Instant::now();

        // set qdisc rates to 95% of base rate to avoid load traps
        self.state_dl.current_rate = self.config.download_base_kbits * 0.95;
        self.state_ul.current_rate = self.config.upload_base_kbits * 0.95;

        // never start above the configured hard ceiling
        if self.config.download_max_kbits > 0.0 {
            self.state_dl.current_rate = self.state_dl.current_rate.min(self.config.download_max_kbits);
        }
        if self.config.upload_max_kbits > 0.0 {
            self.state_ul.current_rate = self.state_ul.current_rate.min(self.config.upload_max_kbits);
        }

        Netlink::set_qdisc_rate(
            self.state_dl.qdisc,
            self.state_dl.current_rate.round() as u64,
        )?;
        Netlink::set_qdisc_rate(
            self.state_ul.qdisc,
            self.state_ul.current_rate.round() as u64,
        )?;

        const STATS_HEADER: &str = "times,timens,rxload,txload,deltadelaydown,deltadelayup,dlrate,uprate\n";
        // /tmp is RAM-backed on OpenWrt, so keep the stats file bounded
        const STATS_MAX_BYTES: u64 = 1024 * 1024;
        let mut stats_bytes: u64 = 0;
        let mut stats_fd: Option<File> = None;
        let mut stats_fd_inner: File;

        if !self.config.suppress_statistics {
            stats_fd_inner = File::options()
                .create(true)
                .write(true)
                .truncate(true)
                .open(self.config.stats_file.as_str())?;

            stats_fd_inner.write_all(STATS_HEADER.as_bytes())?;
            stats_fd_inner.flush()?;
            stats_bytes = STATS_HEADER.len() as u64;

            stats_fd = Some(stats_fd_inner);
        }

        loop {
            if sleep_or_shutdown(sleep_time) {
                break Ok(());
            }
            let now_t = Instant::now();

            if now_t.duration_since(lastchg_t).as_secs_f64() >= self.config.min_change_interval {
                // if it's been long enough, and the stats indicate needing to change speeds
                // change speeds here

                // The interface can briefly disappear (PPPoE reconnect, ifb recreation);
                // that is not a reason to terminate the daemon.
                let (rx, tx) = match get_interface_stats(&self.config, self.down_direction, self.up_direction) {
                    Ok(stats) => stats,
                    Err(e) => {
                        warn!("Interface stats could not be read ({}), skipping this cycle", e);
                        self.state_dl.needs_qdisc_refresh = true;
                        self.state_ul.needs_qdisc_refresh = true;
                        continue;
                    }
                };

                if rx < self.state_dl.previous_bytes {
                    info!("Download interface byte counter reset detected, refreshing qdisc handle");
                    self.state_dl.needs_qdisc_refresh = true;
                }
                if tx < self.state_ul.previous_bytes {
                    info!("Upload interface byte counter reset detected, refreshing qdisc handle");
                    self.state_ul.needs_qdisc_refresh = true;
                }

                let mut dl_skip_calc = false;
                if self.state_dl.needs_qdisc_refresh {
                    self.refresh_qdisc(Direction::Down);
                    self.state_dl.previous_bytes = rx;
                    self.state_dl.prev_t = now_t;
                    self.state_dl.next_rate = self.state_dl.current_rate;
                    self.state_dl.utilisation = 0.0;
                    self.state_dl.load = 0.0;
                    self.state_dl.status = "HOLD".to_string();
                    dl_skip_calc = true;
                }

                let mut ul_skip_calc = false;
                if self.state_ul.needs_qdisc_refresh {
                    self.refresh_qdisc(Direction::Up);
                    self.state_ul.previous_bytes = tx;
                    self.state_ul.prev_t = now_t;
                    self.state_ul.next_rate = self.state_ul.current_rate;
                    self.state_ul.utilisation = 0.0;
                    self.state_ul.load = 0.0;
                    self.state_ul.status = "HOLD".to_string();
                    ul_skip_calc = true;
                }

                self.state_dl.current_bytes = rx;
                self.state_ul.current_bytes = tx;

                self.update_deltas()?;

                if self.state_dl.deltas.is_empty() || self.state_ul.deltas.is_empty() {
                    let reflector_stats = self.owd_recent.lock_anyhow()?;
                    let is_empty = reflector_stats.is_empty();
                    drop(reflector_stats);

                    if is_empty {
                        if now_t.duration_since(self.last_reselect_time).as_secs() >= 30 {
                            let _ = self.reselect_trigger.send(true);
                            self.last_reselect_time = now_t;
                        }
                    }

                    if !self.is_offline {
                        warn!("No reflector data available, dropping to minimum rates");
                        self.is_offline = true;
                    }
                    self.state_dl.previous_bytes = rx;
                    self.state_dl.prev_t = now_t;
                    self.state_ul.previous_bytes = tx;
                    self.state_ul.prev_t = now_t;
                    // No-op once the rates are applied; retried every cycle if netlink failed
                    self.state_dl.next_rate = self.config.download_min_kbits;
                    self.state_ul.next_rate = self.config.upload_min_kbits;
                    self.apply_rates();
                    continue;
                }

                if self.is_offline {
                    info!("Network connection restored. Resuming rate control.");
                    self.is_offline = false;
                }

                if !dl_skip_calc {
                    self.calculate_rate(Direction::Down)?;
                }
                if !ul_skip_calc {
                    self.calculate_rate(Direction::Up)?;
                }

                let reflectors = self.reflectors_lock.read_anyhow()?;
                let targets: Vec<String> = reflectors.iter().map(|ip| ip.to_string()).collect();
                let target_str = targets.join(", ");
                drop(reflectors);

                let dl_cooldown_left = match self.state_dl.cooldown_until {
                    Some(time) if time > now_t => (time - now_t).as_secs_f64(),
                    _ => 0.0,
                };
                let ul_cooldown_left = match self.state_ul.cooldown_until {
                    Some(time) if time > now_t => (time - now_t).as_secs_f64(),
                    _ => 0.0,
                };

                let dl_cooldown_str = if dl_cooldown_left > 0.0 {
                    format!(" ({:.1}s left)", dl_cooldown_left)
                } else {
                    "".to_string()
                };

                let ul_cooldown_str = if ul_cooldown_left > 0.0 {
                    format!(" ({:.1}s left)", ul_cooldown_left)
                } else {
                    "".to_string()
                };

                if self.state_dl.status == "CONGESTION" {
                    log::debug!("[CONGESTION] DL Target: [{}] | RTT: {:.2}ms | Ceiling: {:.0} Kbps | Dropping to: {} Kbps",
                          target_str, self.state_dl.delta_stat, self.state_dl.congestion_ceiling, self.state_dl.next_rate as u64);
                } else if self.state_dl.status == "PROBING" {
                    log::debug!("[PROBING] DL Target: [{}] | RTT: {:.2}ms | Limit: {} Kbps",
                          target_str, self.state_dl.delta_stat, self.state_dl.next_rate as u64);
                } else if self.state_dl.status == "COOLDOWN" || self.state_dl.status == "HOLD" {
                    log::debug!("[{}] DL Target: [{}] | RTT: {:.2}ms | Holding at: {} Kbps{}",
                          self.state_dl.status, target_str, self.state_dl.delta_stat, self.state_dl.next_rate as u64, dl_cooldown_str);
                }

                if self.state_ul.status == "CONGESTION" {
                    log::debug!("[CONGESTION] UL Target: [{}] | RTT: {:.2}ms | Ceiling: {:.0} Kbps | Dropping to: {} Kbps",
                          target_str, self.state_ul.delta_stat, self.state_ul.congestion_ceiling, self.state_ul.next_rate as u64);
                } else if self.state_ul.status == "PROBING" {
                    log::debug!("[PROBING] UL Target: [{}] | RTT: {:.2}ms | Limit: {} Kbps",
                          target_str, self.state_ul.delta_stat, self.state_ul.next_rate as u64);
                } else if self.state_ul.status == "COOLDOWN" || self.state_ul.status == "HOLD" {
                    log::debug!("[{}] UL Target: [{}] | RTT: {:.2}ms | Holding at: {} Kbps{}",
                          self.state_ul.status, target_str, self.state_ul.delta_stat, self.state_ul.next_rate as u64, ul_cooldown_str);
                }

                let _ = std::io::stdout().flush();

                if self.state_dl.next_rate != self.state_dl.current_rate
                    || self.state_ul.next_rate != self.state_ul.current_rate
                {
                    log::debug!(
                        "self.state_ul.next_rate {} self.state_dl.next_rate {}",
                        self.state_ul.next_rate, self.state_dl.next_rate
                    );
                }

                self.apply_rates();

                let stats_time = Time::new(ClockId::Realtime);
                debug!(
                    "{},{},{},{},{},{},{},{}",
                    stats_time.secs(),
                    stats_time.nsecs(),
                    self.state_dl.load,
                    self.state_ul.load,
                    self.state_dl.delta_stat,
                    self.state_ul.delta_stat,
                    self.state_dl.current_rate as u64,
                    self.state_ul.current_rate as u64
                );

                if let Some(ref mut fd) = stats_fd {
                    let line = format!(
                        "{},{},{},{},{},{},{},{}\n",
                        stats_time.secs(),
                        stats_time.nsecs(),
                        self.state_dl.load,
                        self.state_ul.load,
                        self.state_dl.delta_stat,
                        self.state_ul.delta_stat,
                        self.state_dl.current_rate as u64,
                        self.state_ul.current_rate as u64
                    );
                    if stats_bytes + line.len() as u64 > STATS_MAX_BYTES {
                        // Start over: truncate and rewind (the fd is not opened in append mode)
                        use std::io::Seek;
                        if fd.set_len(0).and_then(|_| fd.rewind()).is_ok() {
                            let _ = fd.write_all(STATS_HEADER.as_bytes());
                            stats_bytes = STATS_HEADER.len() as u64;
                        }
                    }
                    match fd.write_all(line.as_bytes()) {
                        Ok(()) => stats_bytes += line.len() as u64,
                        Err(e) => warn!("Failed to write statistics: {}", e),
                    }
                }

                lastchg_t = now_t;
            }
        }
    }
}
