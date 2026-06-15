use std::fs;
use std::io::{Read, Write};
use std::net::TcpStream;
use std::thread;
use std::time::{Duration, Instant};

use sysinfo::System;

// ================================================================
// CONFIGURATION — modifier avant compilation ou passer en arguments
// ================================================================
const SERVER_IP:      &str = "10.42.0.1";
const SERVER_PORT:    u16  = 8080;
const DEVICE_NAME:    &str = "linux_host";
const OS_NAME:        &str = "linux";
const SEND_INTERVAL:  u64  = 5;    // secondes entre chaque envoi
const SOCKET_TIMEOUT: u64  = 5;    // timeout TCP en secondes

// Interface réseau à surveiller pour M4/M5/M6
// Modifier selon votre système : "eth0", "wlan0", "ens33", "wlp2s0", etc.
const NET_INTERFACE:  &str = "wlan0";

// ================================================================
// MÉTRIQUES
// ================================================================

/// Contient les 10 métriques M1–M10.
#[derive(Debug, Default)]
struct Metrics {
    cpu_usage_pct:   u32,   // M1
    free_heap_bytes: u64,   // M2  (u64 car RAM peut dépasser 4 GB)
    uptime_ms:       u64,   // M3
    bytes_tx:        u64,   // M4
    bytes_rx:        u64,   // M5
    net_errors:      u64,   // M6
    stack_usage_pct: u32,   // M7
    idle_ratio_pct:  u32,   // M8
    rssi_dbm:        i32,   // M9
    reset_count:     u32,   // M10
}

/// Dérive le champ `status` depuis les métriques.
fn derive_status(m: &Metrics) -> &'static str {
    if m.cpu_usage_pct > 80    { return "cpu_saturated"; }
    if m.free_heap_bytes < 4096 { return "heap_low"; }
    if m.net_errors > 3        { return "net_degraded"; }
    if m.stack_usage_pct > 85  { return "stack_overflow_risk"; }
    "ok"
}

// ================================================================
// COLLECTE M1 — CPU usage (%) et M8 — Idle ratio (%)
//
// Lit /proc/stat deux fois avec un délai de 200 ms.
// cpu_usage = (total_work_delta / total_delta) * 100
// ================================================================

#[derive(Default, Clone)]
struct CpuSnapshot {
    user:    u64,
    nice:    u64,
    system:  u64,
    idle:    u64,
    iowait:  u64,
    irq:     u64,
    softirq: u64,
    steal:   u64,
}

impl CpuSnapshot {
    fn total(&self) -> u64 {
        self.user + self.nice + self.system + self.idle
            + self.iowait + self.irq + self.softirq + self.steal
    }
    fn idle_total(&self) -> u64 {
        self.idle + self.iowait
    }
    fn work_total(&self) -> u64 {
        self.total() - self.idle_total()
    }
}

fn read_cpu_snapshot() -> Option<CpuSnapshot> {
    let content = fs::read_to_string("/proc/stat").ok()?;
    let first_line = content.lines().next()?;
    // Format : "cpu  user nice system idle iowait irq softirq steal ..."
    let mut parts = first_line.split_whitespace();
    parts.next(); // skip "cpu"
    let mut snap = CpuSnapshot::default();
    snap.user    = parts.next()?.parse().ok()?;
    snap.nice    = parts.next()?.parse().ok()?;
    snap.system  = parts.next()?.parse().ok()?;
    snap.idle    = parts.next()?.parse().ok()?;
    snap.iowait  = parts.next()?.parse().ok()?;
    snap.irq     = parts.next()?.parse().ok()?;
    snap.softirq = parts.next()?.parse().ok()?;
    snap.steal   = parts.next().and_then(|s| s.parse().ok()).unwrap_or(0);
    Some(snap)
}

/// Retourne (cpu_usage_pct, idle_ratio_pct) mesurés sur 200 ms.
fn measure_cpu() -> (u32, u32) {
    let before = match read_cpu_snapshot() {
        Some(s) => s,
        None    => return (0, 0),
    };
    thread::sleep(Duration::from_millis(200));
    let after = match read_cpu_snapshot() {
        Some(s) => s,
        None    => return (0, 0),
    };

    let total_delta = after.total().saturating_sub(before.total());
    if total_delta == 0 {
        return (0, 100);
    }

    let work_delta = after.work_total().saturating_sub(before.work_total());
    let idle_delta = after.idle_total().saturating_sub(before.idle_total());

    let cpu_pct  = ((work_delta * 100) / total_delta) as u32;
    let idle_pct = ((idle_delta * 100) / total_delta) as u32;

    (cpu_pct.min(100), idle_pct.min(100))
}

// ================================================================
// COLLECTE M2 — Free heap / RAM libre (octets)
// Lit /proc/meminfo → MemAvailable (plus précis que MemFree).
// ================================================================

fn read_free_memory() -> u64 {
    let content = match fs::read_to_string("/proc/meminfo") {
        Ok(c)  => c,
        Err(_) => return 0,
    };
    for line in content.lines() {
        if line.starts_with("MemAvailable:") {
            // Format : "MemAvailable:   12345678 kB"
            if let Some(kb_str) = line.split_whitespace().nth(1) {
                if let Ok(kb) = kb_str.parse::<u64>() {
                    return kb * 1024; // convertir en octets
                }
            }
        }
    }
    0
}

// ================================================================
// COLLECTE M3 — Uptime système (ms)
// Lit /proc/uptime → premier champ = secondes (float).
// ================================================================

fn read_uptime_ms() -> u64 {
    let content = match fs::read_to_string("/proc/uptime") {
        Ok(c)  => c,
        Err(_) => return 0,
    };
    // Format : "12345.67 890.12"  (uptime_total  uptime_idle)
    if let Some(part) = content.split_whitespace().next() {
        if let Ok(secs) = part.parse::<f64>() {
            return (secs * 1000.0) as u64;
        }
    }
    0
}

// ================================================================
// COLLECTE M4/M5/M6 — Trafic réseau et erreurs
// Lit /proc/net/dev pour l'interface NET_INTERFACE.
//
// Format de /proc/net/dev (colonnes) :
//   Interface | RX bytes packets errs drop ... | TX bytes packets errs ...
// ================================================================

#[derive(Default)]
struct NetStats {
    bytes_rx:   u64,
    bytes_tx:   u64,
    errors_rx:  u64,
    errors_tx:  u64,
}

fn read_net_stats(interface: &str) -> NetStats {
    let content = match fs::read_to_string("/proc/net/dev") {
        Ok(c)  => c,
        Err(_) => return NetStats::default(),
    };

    for line in content.lines() {
        let trimmed = line.trim();
        if !trimmed.starts_with(interface) {
            continue;
        }
        // Format : "wlan0:  RXbytes RXpkts RXerrs ... TXbytes TXpkts TXerrs ..."
        let after_colon = match trimmed.find(':') {
            Some(pos) => &trimmed[pos + 1..],
            None      => continue,
        };
        let cols: Vec<u64> = after_colon
            .split_whitespace()
            .filter_map(|s| s.parse().ok())
            .collect();

        // Colonnes (0-indexed après les deux-points) :
        //  0 = RX bytes
        //  1 = RX packets
        //  2 = RX errs
        //  8 = TX bytes
        //  9 = TX packets
        // 10 = TX errs
        if cols.len() >= 11 {
            return NetStats {
                bytes_rx:  cols[0],
                bytes_tx:  cols[8],
                errors_rx: cols[2],
                errors_tx: cols[10],
            };
        }
    }
    NetStats::default()
}

// ================================================================
// COLLECTE M7 — Stack / mémoire virtuelle du processus (%)
//
// Sur Linux, on lit /proc/self/status → VmRSS (RAM physique utilisée
// par ce processus) et on calcule le % par rapport à la RAM totale.
// C'est un proxy raisonnable de la charge mémoire du processus.
// ================================================================

fn read_process_mem_pct() -> u32 {
    // Lire RAM totale depuis /proc/meminfo
    let meminfo = match fs::read_to_string("/proc/meminfo") {
        Ok(c)  => c,
        Err(_) => return 0,
    };
    let mut mem_total_kb: u64 = 0;
    for line in meminfo.lines() {
        if line.starts_with("MemTotal:") {
            if let Some(kb) = line.split_whitespace().nth(1) {
                mem_total_kb = kb.parse().unwrap_or(0);
                break;
            }
        }
    }
    if mem_total_kb == 0 { return 0; }

    // Lire RSS de ce processus depuis /proc/self/status
    let status = match fs::read_to_string("/proc/self/status") {
        Ok(c)  => c,
        Err(_) => return 0,
    };
    for line in status.lines() {
        if line.starts_with("VmRSS:") {
            if let Some(kb) = line.split_whitespace().nth(1) {
                let rss_kb: u64 = kb.parse().unwrap_or(0);
                return ((rss_kb * 100) / mem_total_kb).min(100) as u32;
            }
        }
    }
    0
}

// ================================================================
// COLLECTE M9 — RSSI Wi-Fi (dBm)
// Lit /proc/net/wireless pour l'interface NET_INTERFACE.
//
// Format : "  wlan0: 0000   -45.  -78.    0.   0   0   0   0   0   0"
//           (colonnes : status link level noise ...)
//           colonne 3 = level = RSSI en dBm (avec un point de suffixe)
// ================================================================

fn read_rssi(interface: &str) -> i32 {
    let content = match fs::read_to_string("/proc/net/wireless") {
        Ok(c)  => c,
        Err(_) => return 0,
    };
    for line in content.lines() {
        let trimmed = line.trim();
        if !trimmed.starts_with(interface) {
            continue;
        }
        // Retirer le préfixe "wlan0:"
        let after = match trimmed.find(':') {
            Some(p) => &trimmed[p + 1..],
            None    => continue,
        };
        let cols: Vec<&str> = after.split_whitespace().collect();
        // col[0] = status, col[1] = link, col[2] = level (RSSI)
        if cols.len() >= 3 {
            // Le niveau peut être "−78." ou "−78" — retirer le point final
            let raw = cols[2].trim_end_matches('.');
            if let Ok(val) = raw.parse::<i32>() {
                return val;
            }
        }
    }
    0
}

// ================================================================
// COLLECTE M10 — Reset count
//
// Sur Linux, le "reset count" n'existe pas au sens embarqué.
// On lit /proc/sys/kernel/random/boot_id (UUID unique par boot)
// et on maintient un compteur en mémoire : chaque nouvelle exécution
// du binaire représente un "démarrage applicatif".
// g_reset_count est incrémenté une fois au démarrage.
// ================================================================

fn get_boot_count() -> u32 {
    // Retourne toujours 1 : ce processus a démarré une fois.
    // Pour un compteur persistant, sauvegarder dans un fichier /var/run/metrics_count.
    1
}

// ================================================================
// SÉRIALISATION JSON
// Pas de serde — format manuel pour garder les dépendances minimales.
// ================================================================

fn build_json(m: &Metrics, seq: u32) -> String {
    let status = derive_status(m);
    format!(
        r#"{{"device":"{device}","os":"{os}","seq":{seq},"uptime_ms":{uptime},"cpu_usage_pct":{cpu},"free_heap_bytes":{heap},"stack_usage_pct":{stack},"idle_ratio_pct":{idle},"bytes_tx":{tx},"bytes_rx":{rx},"net_errors":{errors},"rssi_dbm":{rssi},"reset_count":{resets},"status":"{status}"}}"#,
        device  = DEVICE_NAME,
        os      = OS_NAME,
        seq     = seq,
        uptime  = m.uptime_ms,
        cpu     = m.cpu_usage_pct,
        heap    = m.free_heap_bytes,
        stack   = m.stack_usage_pct,
        idle    = m.idle_ratio_pct,
        tx      = m.bytes_tx,
        rx      = m.bytes_rx,
        errors  = m.net_errors,
        rssi    = m.rssi_dbm,
        resets  = m.reset_count,
        status  = status,
    )
}

// ================================================================
// COLLECTE COMPLÈTE — assemble M1–M10
// ================================================================

fn collect_metrics(reset_count: u32) -> Metrics {
    // M1 + M8 : mesure CPU sur 200 ms (bloquant mais précis)
    let (cpu_usage_pct, idle_ratio_pct) = measure_cpu();

    // M2 : RAM disponible
    let free_heap_bytes = read_free_memory();

    // M3 : uptime système
    let uptime_ms = read_uptime_ms();

    // M4 + M5 + M6 : trafic réseau
    let net = read_net_stats(NET_INTERFACE);
    let bytes_tx   = net.bytes_tx;
    let bytes_rx   = net.bytes_rx;
    let net_errors = net.errors_rx + net.errors_tx;

    // M7 : utilisation mémoire du processus (%)
    let stack_usage_pct = read_process_mem_pct();

    // M9 : RSSI Wi-Fi
    let rssi_dbm = read_rssi(NET_INTERFACE);

    // M10 : reset count
    let reset_count = reset_count;

    Metrics {
        cpu_usage_pct,
        free_heap_bytes,
        uptime_ms,
        bytes_tx,
        bytes_rx,
        net_errors,
        stack_usage_pct,
        idle_ratio_pct,
        rssi_dbm,
        reset_count,
    }
}

// ================================================================
// ENVOI HTTP POST
// ================================================================

fn send_metrics(seq: u32, m: &Metrics) -> Result<(), String> {
    let json = build_json(m, seq);
    let json_len = json.len();

    // Construire la requête HTTP/1.0
    let request = format!(
        "POST /metrics HTTP/1.0\r\nHost: {ip}:{port}\r\nContent-Type: application/json\r\nContent-Length: {len}\r\nConnection: close\r\n\r\n{body}",
        ip   = SERVER_IP,
        port = SERVER_PORT,
        len  = json_len,
        body = json,
    );

    // Connexion TCP
    let addr = format!("{}:{}", SERVER_IP, SERVER_PORT);
    let timeout = Duration::from_secs(SOCKET_TIMEOUT);

    let mut stream = TcpStream::connect(&addr)
        .map_err(|e| format!("TCP connect failed: {}", e))?;
    stream.set_read_timeout(Some(timeout))
        .map_err(|e| format!("set_read_timeout: {}", e))?;
    stream.set_write_timeout(Some(timeout))
        .map_err(|e| format!("set_write_timeout: {}", e))?;

    // Envoi
    stream.write_all(request.as_bytes())
        .map_err(|e| format!("TCP send failed: {}", e))?;

    // Lecture de l'ACK (optionnel — on lit juste pour confirmer)
    let mut response = Vec::new();
    let _ = stream.read_to_end(&mut response);

    if !response.is_empty() {
        // Afficher la première ligne de la réponse HTTP
        if let Ok(resp_str) = std::str::from_utf8(&response) {
            if let Some(first_line) = resp_str.lines().next() {
                println!("  ACK : {}", first_line);
            }
        }
    }

    Ok(())
}

// ================================================================
// AFFICHAGE CONSOLE
// ================================================================

fn print_metrics(seq: u32, m: &Metrics) {
    let status = derive_status(m);
    let uptime_s  = m.uptime_ms / 1000;
    let uptime_h  = uptime_s / 3600;
    let uptime_m  = (uptime_s % 3600) / 60;
    let uptime_s2 = uptime_s % 60;

    println!("┌─────────────────────────────────────────────┐");
    println!("│ seq={:<6}  device={}  os={}      │",
             seq, DEVICE_NAME, OS_NAME);
    println!("│ status: {:<36}│", status);
    println!("├─────────────────────────────────────────────┤");
    println!("│ M1  CPU usage     : {:>3}%                    │", m.cpu_usage_pct);
    println!("│ M2  Free RAM      : {:>10} B ({:.1} MB)   │",
             m.free_heap_bytes,
             m.free_heap_bytes as f64 / 1_048_576.0);
    println!("│ M3  Uptime        : {:02}h{:02}m{:02}s               │",
             uptime_h, uptime_m, uptime_s2);
    println!("│ M4  Bytes TX      : {:>12} B            │", m.bytes_tx);
    println!("│ M5  Bytes RX      : {:>12} B            │", m.bytes_rx);
    println!("│ M6  Net errors    : {:>6}                  │", m.net_errors);
    println!("│ M7  Proc mem      : {:>3}%                    │", m.stack_usage_pct);
    println!("│ M8  Idle ratio    : {:>3}%                    │", m.idle_ratio_pct);
    println!("│ M9  RSSI          : {:>+4} dBm                │", m.rssi_dbm);
    println!("│ M10 Reset count   : {:>3}                     │", m.reset_count);
    println!("└─────────────────────────────────────────────┘");
}

// ================================================================
// MAIN
// ================================================================

fn main() {
    println!("╔═════════════════════════════════════════════╗");
    println!("║  rust_metrics_linux — Collecteur IoT Linux  ║");
    println!("╠═════════════════════════════════════════════╣");
    println!("║  Serveur  : {}:{}               ║", SERVER_IP, SERVER_PORT);
    println!("║  Device   : {:<33}║", DEVICE_NAME);
    println!("║  Interface: {:<33}║", NET_INTERFACE);
    println!("║  Intervalle: {} s                            ║", SEND_INTERVAL);
    println!("╚═════════════════════════════════════════════╝");
    println!();

    // Vérification rapide des sources de métriques disponibles
    println!("[init] Vérification des sources de métriques...");
    check_sources();
    println!();

    let reset_count = get_boot_count();
    let mut seq: u32 = 0;

    loop {
        seq += 1;
        let t_start = Instant::now();

        println!("[{}] Collecte seq={}...",
                 chrono_now(),
                 seq);

        // Collecter les métriques
        let m = collect_metrics(reset_count);

        // Afficher dans la console
        print_metrics(seq, &m);

        // Envoyer au serveur
        match send_metrics(seq, &m) {
            Ok(())   => println!("  → Envoi OK\n"),
            Err(e)   => println!("  → Erreur envoi : {}\n", e),
        }

        // Attendre jusqu'au prochain cycle (en tenant compte du temps écoulé)
        let elapsed = t_start.elapsed();
        let interval = Duration::from_secs(SEND_INTERVAL);
        if elapsed < interval {
            thread::sleep(interval - elapsed);
        }
    }
}

// ================================================================
// UTILITAIRES
// ================================================================

/// Timestamp lisible HH:MM:SS
fn chrono_now() -> String {
    // Lecture directe de /proc/uptime pour éviter une dépendance chrono
    // On utilise l'horloge système via CLOCK_REALTIME
    use std::time::{SystemTime, UNIX_EPOCH};
    let secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();
    let h = (secs / 3600) % 24;
    let m = (secs / 60) % 60;
    let s = secs % 60;
    format!("{:02}:{:02}:{:02}", h, m, s)
}

/// Vérifie que les fichiers /proc nécessaires sont lisibles.
fn check_sources() {
    let sources = [
        ("/proc/stat",              "M1/M8 CPU usage"),
        ("/proc/meminfo",           "M2 Free RAM"),
        ("/proc/uptime",            "M3 Uptime"),
        ("/proc/net/dev",           "M4/M5/M6 Trafic réseau"),
        ("/proc/self/status",       "M7 Process mem"),
        ("/proc/net/wireless",      "M9 RSSI Wi-Fi"),
    ];

    for (path, label) in &sources {
        let ok = fs::metadata(path).is_ok();
        println!("  [{}] {}  ({})",
                 if ok { "✓" } else { "✗" },
                 path,
                 label);
    }

    // Vérifier l'interface réseau
    let net_content = fs::read_to_string("/proc/net/dev").unwrap_or_default();
    let iface_found = net_content.contains(NET_INTERFACE);
    println!("  [{}] Interface '{}' dans /proc/net/dev",
             if iface_found { "✓" } else { "✗ ABSENT" },
             NET_INTERFACE);

    if !iface_found {
        println!();
        println!("  ⚠  Interface '{}' introuvable.", NET_INTERFACE);
        println!("     Interfaces disponibles :");
        for line in net_content.lines().skip(2) {
            if let Some(name) = line.split(':').next() {
                println!("       - {}", name.trim());
            }
        }
        println!("     Modifier NET_INTERFACE dans src/main.rs");
    }
}