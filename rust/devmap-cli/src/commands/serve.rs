use std::path::PathBuf;

use devmap_serve::{default_ipc_path_for, Daemon, ShutdownSignals};
use devmap_store::Store;

use crate::cli::{root_parser, Cli};
use crate::output::{emit_json, ensure_parent};

#[derive(clap::Args)]
#[group(id = "Serve")]
pub(crate) struct Args {
    #[arg(value_parser = root_parser())]
    pub(crate) path: Option<PathBuf>,
    #[arg(long)]
    pub(crate) socket: Option<PathBuf>,
    /// Print the IPC endpoint this repository would be served on and exit,
    /// without starting a daemon, opening a store, or creating any file.
    ///
    /// Exists so a second implementation of the socket-path formula can be
    /// checked against this one. The Python client derives the same path
    /// without spawning anything, and when the two disagree each side
    /// starts its own daemon against one store — a divergence that is
    /// invisible from either side.
    #[arg(long)]
    pub(crate) print_socket_path: bool,
    /// Opt-in language-server enrichment on daemon drains. Off by default so
    /// syntax-only watcher latency and memory footprint stay unchanged.
    #[arg(long)]
    pub(crate) lsp: bool,
    /// Wall-clock timeout in seconds for each daemon drain's `--lsp` pass (default: 90).
    #[arg(long, value_name = "SECS", requires = "lsp")]
    pub(crate) lsp_timeout: Option<u64>,
    /// Resident memory cap in MiB for each `--lsp` server process (default: 2048; 0 disables).
    #[arg(long, value_name = "MB", requires = "lsp")]
    pub(crate) lsp_memory_mb: Option<u64>,
    /// Maximum unresolved files opened per `--lsp` server during a drain (default: 256).
    #[arg(long, value_name = "N", requires = "lsp")]
    pub(crate) lsp_max_files: Option<usize>,
    /// Opt in to handling `IpcCommand::Build` requests from `devmap build`
    /// clients over the 0600 local IPC socket. Off by default so the socket
    /// stays read-only for queries and only the daemon's watcher/drain loop
    /// writes to the store.
    #[arg(long)]
    pub(crate) allow_ipc_build: bool,
}

/// How often a start that is waiting on a seed's writer lock says so.
const WAIT_REPORT_EVERY: std::time::Duration = std::time::Duration::from_secs(5);

/// Open the store, creating it if it is absent.
///
/// Creating a store waits for the writer lock a seed holds while it places its
/// sidecars and store (`Store::open` does it for any creator). Done in the
/// open, that wait is silent for up to `Store::WRITER_LOCK_WAIT`, and a host
/// whose start timeout is shorter sees a hang it cannot name. So a creating
/// start takes the lock itself, on a blocking thread, naming the wait on stderr
/// when it begins and every few seconds after. `Store::open` on the same
/// thread then recognises the lock as held and does not wait again.
///
/// A stop signal ends the start: the wait is abandoned, and a signal that
/// lands after the lock was taken (creation, migration) is honoured when the
/// open returns instead of being dropped. `signals` is the daemon's own set,
/// installed by the caller before this runs, so a signal this function has not
/// read is still pending for the daemon.
///
/// A `--db` that is a dangling symlink counts as absent (the open creates the
/// store at its target), so it takes the same watched path.
async fn open_store(cli: &Cli, signals: &mut ShutdownSignals) -> anyhow::Result<Store> {
    let db = cli.db();
    let absent = matches!(
        std::fs::metadata(&db),
        Err(ref error) if error.kind() == std::io::ErrorKind::NotFound
    );
    if !absent {
        return Ok(Store::open(db)?);
    }
    let cancel = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let waiter = {
        let cancel = std::sync::Arc::clone(&cancel);
        let db = db.clone();
        tokio::task::spawn_blocking(move || create_store_under_lock(&db, &cancel))
    };
    tokio::pin!(waiter);
    let mut stopped_by = None;
    let outcome = loop {
        tokio::select! {
            outcome = &mut waiter => break outcome,
            signal = signals.recv(), if stopped_by.is_none() => {
                cancel.store(true, std::sync::atomic::Ordering::Relaxed);
                stopped_by = Some(signal);
            }
        }
    };
    if let Some(signal) = stopped_by {
        anyhow::bail!(
            "devmap serve: start cancelled by {signal} while creating the store at {db:?}"
        );
    }
    outcome?
}

fn create_store_under_lock(
    db: &std::path::Path,
    cancel: &std::sync::atomic::AtomicBool,
) -> anyhow::Result<Store> {
    let mut reported = None::<std::time::Duration>;
    let guard = Store::lock_writer_at_watched(db, Store::WRITER_LOCK_WAIT, &mut |wait| {
        if cancel.load(std::sync::atomic::Ordering::Relaxed) {
            return std::ops::ControlFlow::Break(());
        }
        if reported.is_none_or(|at| wait.waited >= at + WAIT_REPORT_EVERY) {
            reported = Some(wait.waited);
            // `{:?}` on the path: a store path with a newline or a forged
            // `pid=` in it must not be able to write a state line of its own.
            eprintln!(
                "devmap serve: state=waiting_for_seed_writer_lock store={db:?} pid={} \
                 waited_s={} bound_s={}",
                wait.holder_pid(),
                wait.waited.as_secs(),
                wait.bound.as_secs()
            );
        }
        std::ops::ControlFlow::Continue(())
    })
    .map_err(|error| {
        anyhow::anyhow!(
            "a new devmap store at {db:?} could not be created: the writer lock that keeps a \
             seed's placement and this creation apart could not be taken: {error:#}"
        )
    })?;
    if let Some(waited) = reported {
        eprintln!(
            "devmap serve: state=writer_lock_acquired store={db:?} waited_s={}",
            waited.as_secs()
        );
    }
    let store = Store::open(db)?;
    drop(guard);
    Ok(store)
}

pub(crate) async fn run(cli: &Cli, args: &Args) -> anyhow::Result<()> {
    let Args {
        path,
        socket,
        print_socket_path,
        lsp,
        lsp_timeout,
        lsp_memory_mb,
        lsp_max_files,
        allow_ipc_build,
    } = args;
    // Canonicalize once, here: the daemon's watcher, reconcile sweep
    // and path-containment guards each canonicalized independently
    // before, and a non-canonical root (a symlinked tmpdir, `.`) made
    // the IPC identity hash — and therefore the socket path — differ
    // between invocations of the same repository.
    //
    // `default_ipc_path_for` canonicalizes too, so the two agree; this
    // one is what the daemon is *rooted* at.
    if let (Some(flag), Some(positional)) = (&cli.root, path) {
        let same = flag == positional
            || matches!(
                (flag.canonicalize(), positional.canonicalize()),
                (Ok(a), Ok(b)) if a == b
            );
        if !same {
            anyhow::bail!(
                "--root {} and the serve path {} name different repositories; the store comes \
                 from --root and the endpoint from the path. Pass one of them",
                flag.display(),
                positional.display()
            );
        }
    }
    let root = cli.root_hint().canonicalize()?;
    let ipc_path = socket
        .clone()
        .unwrap_or_else(|| default_ipc_path_for(&root));

    // Before the store is touched: `--print-socket-path` must create
    // nothing, and `Store::open` creates the database file.
    if *print_socket_path {
        if cli.json {
            emit_json(cli, &serde_json::json!({"socket": ipc_path}))?;
        } else {
            outln!("{}", ipc_path.display());
        }
        return Ok(());
    }

    let lsp_config = if *lsp {
        let mut config = devmap_resolve::lsp::LspEnrichmentConfig::default();
        if let Some(secs) = lsp_timeout {
            let budget = std::time::Duration::from_secs(*secs);
            config.pass_budget = budget;
            config.load_budget = config.load_budget.min(budget);
        }
        if let Some(mb) = lsp_memory_mb {
            config.memory_cap_bytes = (*mb > 0).then(|| mb.saturating_mul(1024 * 1024));
        }
        if let Some(max_files) = lsp_max_files {
            config.file_budget = *max_files;
        }
        Some(config)
    } else {
        None
    };

    // Before creating or opening a standalone `devmap.sqlite`, check whether
    // this worktree is a Format-3 stacked lane (`stack_lease.json` present and
    // no standalone `devmap.sqlite`). Opening `StackedStore::open_if_leased`
    // avoids creating an empty `devmap.sqlite` beside the lease.
    let lease_path = devmap_extract::paths::stack_lease_path(&root);
    if cli.db.is_none() && !cli.db().is_file() && lease_path.is_file() {
        let signals = ShutdownSignals::install()?;
        if let Some(stacked) = devmap_query::StackedStore::open_if_leased(&root)? {
            let daemon = Daemon::new_stacked(stacked, root)
                .with_shutdown_signals(signals)
                .with_build_id(env!("DEVMAP_BUILD_ID"))
                .with_store_path(lease_path)
                .with_ipc_path(ipc_path)
                .with_ipc_build_enabled(*allow_ipc_build)
                .with_lsp_config(lsp_config);
            daemon.run_loop().await?;
            return Ok(());
        }
    }

    ensure_parent(&cli.db())?;
    // Whose store this is comes before the open, which migrates and heals. The
    // daemon is the longest-lived writer of the store, so it proves ownership
    // the way `build` and `repair` do, from a read that writes nothing. Every
    // other store open of the MCP server is read-only and cannot migrate.
    Store::refuse_a_live_foreign_owner_before_open(&cli.db(), &root)?;
    // Before the store is opened and kept until the daemon's loop runs: a stop
    // signal that arrives while the store is created or migrated is still
    // pending then, and tokio does not replay one to a later subscriber.
    let mut signals = ShutdownSignals::install()?;
    let store = open_store(cli, &mut signals).await?;
    let daemon = Daemon::new(store, root)
        .with_shutdown_signals(signals)
        .with_build_id(env!("DEVMAP_BUILD_ID"))
        // So the daemon can notice its own store being deleted or
        // replaced at the same path and exit, instead of serving a
        // removed inode until its idle bound expires half an hour later.
        .with_store_path(cli.db())
        .with_ipc_path(ipc_path)
        .with_ipc_build_enabled(*allow_ipc_build)
        .with_lsp_config(lsp_config);
    daemon.run_loop().await?;
    Ok(())
}
