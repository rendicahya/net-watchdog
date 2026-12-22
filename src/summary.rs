//! Ringkasan gangguan dari isi log (dipakai `net-watchdog status`).

use crate::watchdog::format_duration;
use std::time::Duration;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Cause {
    /// PC, LAN, Wi-Fi, atau router tidak terjangkau.
    Local,
    /// Router menjawab tapi internet tidak.
    Upstream,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Outage {
    /// Waktu internet kembali (`yyyy-MM-dd HH:mm:ss`).
    pub ended: String,
    pub secs: u64,
    pub cause: Cause,
    pub restarts: u32,
}

#[derive(Debug, Default, PartialEq, Eq)]
pub struct History {
    pub outages: Vec<Outage>,
    /// Gangguan yang belum pulih: waktu mulai.
    pub ongoing_since: Option<String>,
}

fn cause_of(msg: &str) -> Cause {
    if msg.contains("modem/ISP") {
        Cause::Upstream
    } else {
        Cause::Local
    }
}

/// Kebalikan `format_duration`: "1 mnt 34 dtk" → 94.
fn parse_duration(s: &str) -> Option<u64> {
    let mut total = 0;
    let mut it = s.split_whitespace();
    let mut any = false;
    while let Some(n) = it.next() {
        let n: u64 = n.parse().ok()?;
        total += n * match it.next()? {
            "jam" => 3600,
            "mnt" => 60,
            "dtk" => 1,
            _ => return None,
        };
        any = true;
    }
    any.then_some(total)
}

/// "Internet kembali setelah 1 mnt 34 dtk (5 cek gagal, 1 restart adapter)" → (94, 1)
fn parse_recovery(rest: &str) -> Option<(u64, u32)> {
    let (dur, tail) = rest.split_once(" (")?;
    let restarts = tail
        .split(", ")
        .nth(1)?
        .split_whitespace()
        .next()?
        .parse()
        .ok()?;
    Some((parse_duration(dur)?, restarts))
}

/// Membaca baris log (urut dari terlama) dan mengambil gangguan yang pulih pada/sesudah `since`.
pub fn parse(lines: impl IntoIterator<Item = impl AsRef<str>>, since: &str) -> History {
    let mut h = History::default();
    let mut open: Option<(String, Cause)> = None;
    for line in lines {
        let line = line.as_ref();
        let (Some(ts), Some(msg)) = (line.get(..19), line.get(21..)) else {
            continue;
        };
        if let Some(rest) = msg.strip_prefix("Internet putus: ") {
            open = Some((ts.to_string(), cause_of(rest)));
        } else if let Some(rest) = msg.strip_prefix("Internet kembali setelah ") {
            let cause = open.take().map(|(_, c)| c).unwrap_or(Cause::Local);
            if let Some((secs, restarts)) = parse_recovery(rest)
                && ts >= since
            {
                h.outages.push(Outage {
                    ended: ts.to_string(),
                    secs,
                    cause,
                    restarts,
                });
            }
        } else if msg.starts_with("Watchdog mulai")
            || msg.starts_with("Watchdog berhenti")
            || msg.starts_with("Jeda ")
        {
            // Watchdog membuang gangguan yang sedang tercatat pada kejadian ini.
            open = None;
        }
    }
    h.ongoing_since = open.map(|(ts, _)| ts);
    h
}

pub fn print(h: &History, days: u32) {
    let title = format!("Ringkasan {days} hari terakhir");
    if h.outages.is_empty() && h.ongoing_since.is_none() {
        println!("{title}: tidak ada gangguan");
        return;
    }
    println!("{title}:");
    if let Some(since) = &h.ongoing_since {
        println!("  Sekarang: putus sejak {since}");
    }
    if h.outages.is_empty() {
        return;
    }
    let dur = |s: u64| format_duration(Duration::from_secs(s));
    let total: u64 = h.outages.iter().map(|o| o.secs).sum();
    let longest = h.outages.iter().map(|o| o.secs).max().unwrap_or(0);
    println!(
        "  Gangguan: {} kali, total {}, terlama {}",
        h.outages.len(),
        dur(total),
        dur(longest)
    );
    let local = h.outages.iter().filter(|o| o.cause == Cause::Local).count();
    let upstream = h.outages.len() - local;
    println!("  Penyebab: {local} di PC/LAN/Wi-Fi/router, {upstream} di modem/ISP");
    let restarted = h.outages.iter().filter(|o| o.restarts > 0).count();
    println!("  Restart : {restarted} gangguan perlu restart adapter");
    if let Some(last) = h.outages.last() {
        println!(
            "  Terakhir: pulih {}, setelah putus {}",
            last.ended,
            dur(last.secs)
        );
    }
}

/// `days_from_civil` (H. Hinnant): tanggal → hari sejak 1970-01-01.
fn days_from_civil(y: i64, m: u32, d: u32) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let mp = (m as i64 + 9) % 12;
    let doy = (153 * mp + 2) / 5 + d as i64 - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146097 + doe - 719468
}

fn civil_from_days(z: i64) -> (i64, u32, u32) {
    let z = z + 719468;
    let era = z.div_euclid(146097);
    let doe = z - era * 146097;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    (
        if m <= 2 {
            yoe + era * 400 + 1
        } else {
            yoe + era * 400
        },
        m,
        d,
    )
}

/// Timestamp log `days` hari sebelum `now` (format yang sama, jadi bisa dibandingkan sebagai teks).
pub fn days_before(now: &str, days: u32) -> Option<String> {
    let y: i64 = now.get(0..4)?.parse().ok()?;
    let m: u32 = now.get(5..7)?.parse().ok()?;
    let d: u32 = now.get(8..10)?.parse().ok()?;
    let (y, m, d) = civil_from_days(days_from_civil(y, m, d) - days as i64);
    Some(format!("{y:04}-{m:02}-{d:02}{}", now.get(10..)?))
}

#[cfg(test)]
mod tests {
    use super::*;

    const LOG: &str = "\
2026-12-14 08:00:00  Internet putus: gateway 10.0.0.1 tidak merespons
2026-12-14 08:01:00  Internet kembali setelah 1 mnt 0 dtk (3 cek gagal, 0 restart adapter)
2026-12-20 09:00:00  Watchdog mulai (v0.4.0) — interval 20 dtk
2026-12-20 10:00:00  Internet putus: gateway 10.0.0.1 tidak merespons
2026-12-20 10:00:40  Pemulihan: release/renew DHCP, flush DNS, reconnect Wi-Fi
2026-12-20 10:01:34  Internet kembali setelah 1 mnt 34 dtk (5 cek gagal, 1 restart adapter)
2026-12-21 11:00:00  Internet putus: gateway 10.0.0.1 merespons tapi internet tidak; kemungkinan gangguan modem/ISP
2026-12-21 11:20:00  Internet kembali setelah 20 mnt 0 dtk (60 cek gagal, 0 restart adapter)
2026-12-22 07:00:00  Internet putus: gateway 10.0.0.1 tidak merespons
2026-12-22 07:05:00  Jeda 8 jam 0 mnt sejak cek terakhir (sleep/hibernate?), hitungan direset
2026-12-22 09:00:00  Internet putus: tidak ada adapter Ethernet/Wi-Fi yang terhubung
";

    #[test]
    fn parses_outages_in_window() {
        let h = parse(LOG.lines(), "2026-12-15 12:00:00");
        assert_eq!(
            h.outages,
            vec![
                Outage {
                    ended: "2026-12-20 10:01:34".into(),
                    secs: 94,
                    cause: Cause::Local,
                    restarts: 1
                },
                Outage {
                    ended: "2026-12-21 11:20:00".into(),
                    secs: 1200,
                    cause: Cause::Upstream,
                    restarts: 0
                },
            ]
        );
        assert_eq!(h.ongoing_since.as_deref(), Some("2026-12-22 09:00:00"));
    }

    #[test]
    fn restart_or_sleep_drops_open_outage() {
        let h = parse(LOG.lines().take(10), "2026-01-01 00:00:00");
        assert_eq!(h.outages.len(), 3);
        assert_eq!(h.ongoing_since, None);
    }

    #[test]
    fn duration_roundtrip() {
        for s in [0, 42, 94, 3600 + 120, 5 * 3600] {
            let text = format_duration(Duration::from_secs(s));
            assert_eq!(parse_duration(&text), Some(s), "{text}");
        }
        assert_eq!(parse_duration("abc"), None);
        assert_eq!(parse_duration(""), None);
    }

    #[test]
    fn date_arithmetic() {
        assert_eq!(
            days_before("2026-12-22 13:04:31", 7).unwrap(),
            "2026-12-15 13:04:31"
        );
        assert_eq!(
            days_before("2026-03-02 00:00:00", 7).unwrap(),
            "2026-02-23 00:00:00"
        );
        assert_eq!(
            days_before("2024-03-01 00:00:00", 1).unwrap(),
            "2024-02-29 00:00:00"
        );
        assert_eq!(
            days_before("2027-01-03 05:00:00", 7).unwrap(),
            "2026-12-27 05:00:00"
        );
    }
}
