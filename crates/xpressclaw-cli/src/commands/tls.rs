use std::path::PathBuf;

use clap::Subcommand;
use xpressclaw_core::config::Config;

use super::instance;

#[derive(Subcommand)]
pub enum TlsCommand {
    /// Show TLS configuration, local CA path, fingerprint, and covered SANs
    Info {
        /// Advanced: instance directory containing xpressclaw.yaml
        #[arg(long, value_name = "DIR")]
        instance: Option<PathBuf>,
    },

    /// Print the local Root CA certificate path (or its PEM contents with --pem)
    Ca {
        /// Output the PEM-encoded CA certificate to stdout instead of its file path
        #[arg(long)]
        pem: bool,

        /// Advanced: instance directory containing xpressclaw.yaml
        #[arg(long, value_name = "DIR")]
        instance: Option<PathBuf>,
    },

    /// Show OS-specific commands to trust XpressClaw's local Root CA once
    Trust {
        /// Advanced: instance directory containing xpressclaw.yaml
        #[arg(long, value_name = "DIR")]
        instance: Option<PathBuf>,
    },
}

pub async fn run(command: TlsCommand) -> anyhow::Result<()> {
    match command {
        TlsCommand::Info { instance } => run_info(instance),
        TlsCommand::Ca { pem, instance } => run_ca(pem, instance),
        TlsCommand::Trust { instance } => run_trust(instance),
    }
}

fn load_config(instance_dir: Option<PathBuf>) -> anyhow::Result<(instance::Instance, Config)> {
    let resolved = instance::resolve(instance_dir)?;
    let config = if resolved.config_path().exists() {
        Config::load(&resolved.config_path())?
    } else {
        let mut config = Config::default();
        config.system.data_dir = resolved.root.clone();
        config.system.workspace_dir = resolved.root.join("workspaces");
        config
    };
    Ok((resolved, config))
}

fn run_info(instance_dir: Option<PathBuf>) -> anyhow::Result<()> {
    let (resolved, config) = load_config(instance_dir)?;
    let inst = &config.instance;
    println!("Instance:        {}", resolved.root.display());
    println!("Bind:            {}:{}", inst.bind, inst.port);
    println!("TLS mode:        {}", inst.tls.as_str());
    println!(
        "Effective HTTPS: {}",
        if inst.uses_tls() {
            "yes"
        } else {
            "no (plain HTTP on loopback)"
        }
    );

    if let (Some(cert), Some(key)) = (&inst.tls_cert_path, &inst.tls_key_path) {
        println!("Source:          custom certificate");
        println!(
            "Certificate:     {}",
            xpressclaw_core::external_tools::path_for_external_tool(cert).display()
        );
        println!(
            "Private key:     {}",
            xpressclaw_core::external_tools::path_for_external_tool(key).display()
        );
        return Ok(());
    }

    match xpressclaw_server::tls::read_existing_local_ca_summary(&config.system.data_dir)? {
        Some(summary) => {
            println!("Source:          local Root CA");
            println!(
                "CA certificate:  {}",
                xpressclaw_core::external_tools::path_for_external_tool(&summary.ca_cert_path)
                    .display()
            );
            println!("CA SHA-256:      {}", summary.ca_fingerprint);
            if !summary.sans.is_empty() {
                println!("Covered SANs:    {}", summary.sans.join(", "));
            }
        }
        None => {
            println!(
                "Source:          local Root CA (not yet generated; run `xpressclaw tls trust` or start with HTTPS)"
            );
        }
    }

    Ok(())
}

fn run_ca(pem: bool, instance_dir: Option<PathBuf>) -> anyhow::Result<()> {
    let (_resolved, config) = load_config(instance_dir)?;
    let summary = xpressclaw_server::tls::ensure_local_ca_summary(
        &config.system.data_dir,
        config.instance.bind,
    )?;
    if pem {
        print!("{}", summary.ca_cert_pem);
    } else {
        println!(
            "{}",
            xpressclaw_core::external_tools::path_for_external_tool(&summary.ca_cert_path)
                .display()
        );
    }
    Ok(())
}

fn run_trust(instance_dir: Option<PathBuf>) -> anyhow::Result<()> {
    let (_resolved, config) = load_config(instance_dir)?;
    let summary = xpressclaw_server::tls::ensure_local_ca_summary(
        &config.system.data_dir,
        config.instance.bind,
    )?;
    let ca_path = xpressclaw_core::external_tools::path_for_external_tool(&summary.ca_cert_path);
    let ca_display = ca_path.display();

    println!("XpressClaw Local Root CA");
    println!("  Path:        {ca_display}");
    println!("  SHA-256:     {}", summary.ca_fingerprint);
    println!();
    println!("Trust this certificate once so browsers and mobile devices stop showing warnings:");
    println!();
    println!("  macOS:");
    println!(
        "    sudo security add-trusted-cert -d -r trustRoot -k /Library/Keychains/System.keychain \"{ca_display}\""
    );
    println!();
    println!("  Linux (Debian / Ubuntu):");
    println!("    sudo cp \"{ca_display}\" /usr/local/share/ca-certificates/xpressclaw-ca.crt");
    println!("    sudo update-ca-certificates");
    println!();
    println!("  Linux (Fedora / RHEL / Arch):");
    println!("    sudo cp \"{ca_display}\" /etc/pki/ca-trust/source/anchors/xpressclaw-ca.crt");
    println!("    sudo update-ca-trust");
    println!();
    println!("  Windows (PowerShell):");
    println!("    certutil -addstore -user Root \"{ca_display}\"");
    println!();
    println!("  iOS / Android / other devices on your LAN:");
    println!(
        "    Open http://<host>:{}/api/tls/ca.crt (or Settings -> Instance) to download xpressclaw-ca.crt,",
        config.instance.port
    );
    println!("    then install and enable root trust in your device settings.");

    Ok(())
}
