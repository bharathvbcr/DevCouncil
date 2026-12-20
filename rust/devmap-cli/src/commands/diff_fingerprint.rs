use std::path::PathBuf;

use crate::cli::Cli;
use crate::output::emit_json;

#[derive(clap::Args)]
#[group(id = "DiffFingerprint")]
pub(crate) struct Args {
    /// Base revision of the diff range (`<base>..<head>`).
    #[arg(long)]
    pub(crate) base: String,
    /// Head revision of the diff range (defaults to `HEAD`; ignored when `--working-tree` is set).
    #[arg(long, default_value = "HEAD")]
    pub(crate) head: String,
    /// Compare `--base` against the live working tree on disk instead of `--head`.
    #[arg(long, default_value_t = false)]
    pub(crate) working_tree: bool,
    /// Optional extra repository-relative source files whose current on-disk symbol
    /// signatures should be included (e.g. 1-hop blast cone files).
    #[arg(long = "extra-file")]
    pub(crate) extra_files: Vec<String>,
}

pub(crate) fn run(cli: &Cli, args: &Args) -> anyhow::Result<()> {
    let root: PathBuf = cli.root_hint();
    let fp = if args.working_tree {
        devmap_query::compute_working_tree_diff_fingerprint(&root, &args.base, &args.extra_files)?
    } else {
        devmap_query::compute_diff_fingerprint_with_extra(
            &root,
            &args.base,
            &args.head,
            &args.extra_files,
        )?
    };

    if cli.json {
        emit_json(cli, &serde_json::to_value(&fp)?)?;
    } else {
        outln!(
            "{}..{}: {} changed symbol(s), {} signed bodies, complete={}",
            fp.base_sha,
            fp.head_sha,
            fp.symbols.len(),
            fp.signed_body_count,
            fp.complete,
        );
        if !fp.type1_hash.is_empty() {
            outln!("  type1_hash:     {}", fp.type1_hash);
        }
        if !fp.type2_hash.is_empty() {
            outln!("  type2_hash:     {}", fp.type2_hash);
        }
        outln!("  non_ast_digest: {}", fp.non_ast_digest);
    }
    Ok(())
}
