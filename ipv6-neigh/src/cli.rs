use std::net::SocketAddr as StdSocketAddr;

use clap::Parser;

#[derive(Debug, Parser)]
#[clap()]
pub(crate) struct Cli {
    /// Restrict IPv4 neighbours to private subnets only (10/8, 172.16/12, 192.168/16, 127/8)
    #[clap(long)]
    pub(crate) private_subnet_v4: bool,

    /// Also publish GUA (Global Unicast Address) AAAA records; by default only
    /// ULA (fc00::/7) is published
    #[clap(long)]
    pub(crate) publish_gua: bool,

    /// hickory-dns server address for DNS updates (e.g. "[::1]:53")
    #[clap(short, long, default_value = "[::1]:53")]
    pub(crate) dns_server: StdSocketAddr,

    /// DNS zone to update (e.g. "lan")
    #[clap(short, long, default_value = "lan")]
    pub(crate) zone: String,

    /// Path to TSIG key file (raw HMAC secret)
    #[clap(short, long, default_value = "/etc/hickory-dns/update.key")]
    pub(crate) key_file: std::path::PathBuf,

    /// TSIG key name
    #[clap(short = 'n', long, default_value = "update-key.")]
    pub(crate) key_name: String,

    /// Log level (error, warn, info, debug, trace)
    #[clap(short = 'l', long, default_value = "info")]
    pub(crate) log_level: String,

    /// Probe interval in seconds for active reachability checks (0 to disable)
    #[clap(long, default_value = "15")]
    pub(crate) probe_interval: u64,

    /// Network interface to read the router's own addresses from
    #[clap(long, default_value = "br-lan")]
    pub(crate) router_iface: String,

    /// Additional DNS name to register router addresses under; aliases are DNS labels or FQDNs
    /// reduced to their first label (e.g. "router" or "router.lan" -> "router.lan"); repeatable,
    /// e.g. `--router-alias router --router-alias ns`
    #[clap(long)]
    pub(crate) router_alias: Vec<String>,

    /// Also publish the router's addresses at the zone apex (e.g. "lan." itself)
    #[clap(long)]
    pub(crate) zone_apex: bool,

    /// Maintain learned LAN GUA neighbours using an independent NDP worker
    #[clap(long)]
    pub(crate) keepalive_gua: bool,

    /// Maintain learned LAN ULA neighbours with the same worker (off by default:
    /// it takes over probing DNS-published ULAs from the DNS scheduler)
    #[clap(long)]
    pub(crate) keepalive_ula: bool,

    // Default 30s stays below net.ipv6.neigh.<if>.gc_stale_time (60s by default): a STALE
    // entry not refreshed within that window is GC'd, falling back to multicast NS.
    /// Base NDP probe interval in seconds, applied to both GUA and ULA
    /// (0 disables the keepalive worker for both families)
    #[clap(long, default_value = "30", value_parser = clap::value_parser!(u64).range(0..=86400))]
    pub(crate) keepalive_interval: u64,

    /// Maximum candidates retained per MAC, counted separately for GUA and ULA
    /// (0 disables the keepalive worker for both families)
    #[clap(long, default_value = "8")]
    pub(crate) keepalive_per_host: usize,

    /// Seconds without REACHABLE confirmation before retiring a GUA or ULA candidate
    #[clap(long, default_value = "1800", value_parser = clap::value_parser!(u64).range(1..=604800))]
    pub(crate) keepalive_retention: u64,

    /// Maximum number of ULA AAAA records to publish per device/MAC (oldest pruned first)
    #[clap(long, default_value = "1")]
    pub(crate) max_ula_per_host: usize,

    /// IPv4 subnets for PTR reverse DNS (CIDR notation, e.g. "192.168.3.0/24", repeatable)
    #[clap(long, value_name = "SUBNET")]
    pub(crate) ptr_ipv4_subnet: Vec<String>,

    /// Enable PTR reverse DNS for ULA IPv6 addresses (fc00::/7) via d.f.ip6.arpa
    #[clap(long)]
    pub(crate) ptr_ula: bool,

    /// Query a running daemon's runtime status as JSON and exit
    #[clap(long)]
    pub(crate) status: bool,

    /// Unix socket path used by the daemon status server and CLI client
    #[clap(
        long,
        value_name = "PATH",
        default_value = "/var/run/hickory-dns/ipv6-neigh.sock"
    )]
    pub(crate) status_socket: std::path::PathBuf,
}
