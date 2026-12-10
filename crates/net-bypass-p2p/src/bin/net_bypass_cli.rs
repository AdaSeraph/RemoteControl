use anyhow::{Context, Result};
use clap::{Parser, Subcommand, ValueEnum};
use net_bypass_p2p::{
    EasyTierSupervisor, MeshNodeConfig, NodeRole, bind_bypass_udp, find_nic_by_selector,
    list_network_interfaces, probe_stun_over_socket, select_best_physical_nic,
};
use std::net::SocketAddr;
use std::path::PathBuf;
use std::time::Duration;
use tokio::net::UdpSocket;

#[derive(Parser)]
#[command(
    name = "net-bypass-cli",
    about = "RemotoControl M1 diagnostic & no-TUN VPN-bypass P2P mesh CLI"
)]
struct Cli {
    #[command(subcommand)]
    command: Commands,
}

#[derive(Copy, Clone, ValueEnum)]
enum CliRole {
    Host,
    Client,
}

#[derive(Subcommand)]
enum Commands {
    /// List all OS network interfaces and show physical vs VPN/TUN classification
    ListNics,
    /// Compare default-route UDP STUN vs physical-NIC-bypass UDP STUN (verifies VPN bypass)
    TestBypass {
        /// Optional NIC name, substring, or numeric index (auto-selects best physical NIC if omitted)
        #[arg(long)]
        nic: Option<String>,
        /// STUN server host:port to probe
        #[arg(long, default_value = "stun.miwifi.com:3478")]
        stun: String,
    },
    /// Generate an EasyTier no-TUN userspace TOML config pre-bound to the physical NIC
    GenMeshConfig {
        #[arg(long, value_enum)]
        role: CliRole,
        #[arg(long)]
        network_name: String,
        #[arg(long)]
        network_secret: String,
        #[arg(long)]
        nic: Option<String>,
        #[arg(long, default_value = "easytier-local.toml")]
        out: PathBuf,
    },
    /// Launch and supervise easytier-core with a generated no-TUN TOML config
    StartMesh {
        #[arg(long)]
        config: PathBuf,
        #[arg(long, default_value = "easytier-core.exe")]
        easytier_bin: PathBuf,
    },
}

#[tokio::main]
async fn main() -> Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info")),
        )
        .init();

    let cli = Cli::parse();
    match cli.command {
        Commands::ListNics => cmd_list_nics()?,
        Commands::TestBypass { nic, stun } => cmd_test_bypass(nic, &stun).await?,
        Commands::GenMeshConfig {
            role,
            network_name,
            network_secret,
            nic,
            out,
        } => cmd_gen_mesh_config(role, network_name, network_secret, nic, out)?,
        Commands::StartMesh {
            config,
            easytier_bin,
        } => cmd_start_mesh(config, easytier_bin).await?,
    }

    Ok(())
}

fn cmd_list_nics() -> Result<()> {
    let nics = list_network_interfaces()?;
    let best = select_best_physical_nic().ok();

    println!("Detected {} network interfaces (sorted by bypass priority):\n", nics.len());
    for nic in &nics {
        let tag = if best.as_ref().is_some_and(|b| b.index == nic.index) {
            "[BEST PHYSICAL]"
        } else if nic.is_virtual_or_vpn {
            "[VPN/VIRTUAL]  "
        } else if nic.is_up {
            "[PHYSICAL]     "
        } else {
            "[DOWN]         "
        };

        let ipv4 = nic
            .primary_ipv4()
            .map(|ip| ip.to_string())
            .unwrap_or_else(|| "-".to_string());
        let gws = if nic.gateways.is_empty() {
            "-".to_string()
        } else {
            nic.gateways
                .iter()
                .map(|g| g.to_string())
                .collect::<Vec<_>>()
                .join(", ")
        };

        println!(
            "{tag} idx={:<3} score={:<5} name={:?} | ip={:<15} | gw={} | desc={:?}",
            nic.index, nic.priority_score, nic.name, ipv4, gws, nic.description
        );
        if let Some(reason) = &nic.virtual_reason {
            println!("                 └─ filtered reason: {reason}");
        }
    }

    Ok(())
}

async fn resolve_stun_v4(stun: &str) -> Result<SocketAddr> {
    let addrs: Vec<SocketAddr> = tokio::net::lookup_host(stun)
        .await
        .with_context(|| format!("Failed to resolve STUN host '{stun}'"))?
        .filter(|a| a.is_ipv4())
        .collect();
    addrs
        .into_iter()
        .next()
        .with_context(|| format!("No IPv4 address resolved for STUN host '{stun}'"))
}

async fn cmd_test_bypass(nic_selector: Option<String>, stun: &str) -> Result<()> {
    let nic = match nic_selector {
        Some(sel) => find_nic_by_selector(&sel)?,
        None => select_best_physical_nic()?,
    };

    println!(
        "Selected Physical NIC: idx={} name={:?} ip={:?} desc={:?}",
        nic.index,
        nic.name,
        nic.primary_ipv4(),
        nic.description
    );

    let stun_addr = resolve_stun_v4(stun).await?;
    println!("Resolved STUN server '{stun}' -> {stun_addr}\n");

    let timeout = Duration::from_secs(3);

    // 1. Default route UDP socket (subject to global VPN/TUN if active)
    let default_udp = UdpSocket::bind("0.0.0.0:0").await?;
    print!("[1/2] Default route STUN probe ... ");
    match probe_stun_over_socket(&default_udp, stun_addr, timeout).await {
        Ok(res) => println!(
            "OK | Observed Public={:<21} | RTT={:.2} ms",
            res.mapped_addr,
            res.rtt.as_secs_f64() * 1000.0
        ),
        Err(e) => println!("FAILED ({e})"),
    }

    // 2. Physical NIC bypass UDP socket (IP_UNICAST_IF / IP_BOUND_IF / SO_BINDTODEVICE + physical IP)
    let bypass_udp = bind_bypass_udp(&nic, 0)?;
    print!("[2/2] Physical NIC bypass STUN probe ... ");
    match probe_stun_over_socket(&bypass_udp, stun_addr, timeout).await {
        Ok(res) => println!(
            "OK | Observed Public={:<21} | RTT={:.2} ms",
            res.mapped_addr,
            res.rtt.as_secs_f64() * 1000.0
        ),
        Err(e) => println!("FAILED ({e})"),
    }

    Ok(())
}

fn cmd_gen_mesh_config(
    role: CliRole,
    network_name: String,
    network_secret: String,
    nic_selector: Option<String>,
    out: PathBuf,
) -> Result<()> {
    let nic = match nic_selector {
        Some(sel) => Some(find_nic_by_selector(&sel)?),
        None => select_best_physical_nic().ok(),
    };

    let node_role = match role {
        CliRole::Host => NodeRole::Host,
        CliRole::Client => NodeRole::Client,
    };

    let cfg = MeshNodeConfig::new(node_role, network_name, network_secret, nic.as_ref());
    cfg.write_toml_file(&out)?;

    println!("Generated EasyTier no-TUN config at: {}", out.display());
    if let Some(ip) = &cfg.physical_bind_ip {
        println!("Bound to physical NIC IPv4: {ip} (no_tun = true, bind_device = true)");
    }
    if node_role == NodeRole::Client {
        println!(
            "Client port-forwards ready: connect RustDesk to 127.0.0.1:{} (game input UDP: 127.0.0.1:{})",
            cfg.rustdesk_port, cfg.game_input_port
        );
    }

    Ok(())
}

async fn cmd_start_mesh(config: PathBuf, easytier_bin: PathBuf) -> Result<()> {
    let mut supervisor = EasyTierSupervisor::new(easytier_bin, config);
    supervisor.start().await?;
    println!("EasyTier no-TUN mesh is running. Press Ctrl+C to stop.");
    tokio::signal::ctrl_c().await?;
    supervisor.stop().await?;
    println!("Stopped EasyTier mesh cleanly.");
    Ok(())
}
