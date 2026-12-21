// SPDX-License-Identifier: MIT
//! `git repack` (Documentation/git-repack.adoc,
//! Documentation/config/repack.adoc).
//!
//! Without `-a`/`-A` the reachable loose objects are put into a new pack
//! (`-d` then removes their loose copies). With `-a` everything reachable
//! goes into one new pack; with `-d` the old packs are deleted afterwards,
//! and with `-A` the unreachable objects of those packs are first written
//! as loose objects carrying the pack's modification time (the recorded
//! one for objects of a cruft pack), unless older than
//! `--unpack-unreachable`. `-k` keeps unreachable objects in the new pack
//! instead. Packs with a `.keep` file or named by `--keep-pack` are
//! neither repacked nor deleted. The new pack is written by
//! `ferabido_pack::write` (packed data is reused; delta search comes with
//! #19); `--window`, `--window-memory` and `--threads` are accepted for
//! it. `update-server-info` runs unless `-n` or `repack.updateServerInfo`
//! is false.
//!
//! `--cruft` is `-a`, followed by `pack-objects --cruft` (run as a child
//! process, like git) for the unreachable objects of the packs being
//! replaced and the loose ones: see `housekeeping::cruft`. Existing cruft
//! packs are rewritten into the new one, except those at least
//! `--combine-cruft-below-size` large. `--max-cruft-size` (else
//! `--max-pack-size`) limits the size of the new cruft packs,
//! `--cruft-expiration` drops old unreachable objects, `--expire-to`
//! keeps the dropped ones in a cruft pack elsewhere, and
//! `repack.cruftWindow`, `repack.cruftWindowMemory`, `repack.cruftDepth`
//! and `repack.cruftThreads` override the delta options for the cruft
//! pack.
//!
//! `--geometric=<factor>` keeps the packs (ordered by object count) in a
//! geometric progression: the smallest packs that break it are rolled up,
//! with the loose objects, into one new pack. Cruft packs and kept packs
//! do not take part; without `-l` the packs of alternates do (their
//! objects are copied, the packs stay). With `--write-midx` the MIDX
//! leaves out the rolled-up packs (also without `-d`) and prefers the
//! largest pack left of the progression (else the new one); `-l` with
//! alternates gives up its bitmap. `repack.midxMustContainCruft=false`
//! puts the reachable objects only cruft packs have into the new pack and
//! leaves the cruft packs out of the MIDX, unless the existing MIDX has
//! them.
//!
//! In a repository with a promisor remote (partial clone,
//! Documentation/technical/partial-clone.adoc) promisor packs and other
//! packs are kept apart: `-a`/`-A` put the objects of the promisor packs
//! into one new promisor pack, and the walk for the other pack stops at
//! promisor objects (which may refer to objects that are not here).
//!
//! `--write-midx` writes a multi-pack index of the packs afterwards
//! (`--write-midx=incremental` a new layer of the incremental chain), also
//! after `--geometric`. With both, only the packs of the tip layer take
//! part in the progression (with at least `repack.midxNewLayerThreshold`
//! packs), and the chain is compacted by `repack.midxSplitFactor` (see
//! `LayerPlan`).
//!
//! The walk skips missing reflog entries (with git's warning) but stops at
//! a missing parent of a commit only a reflog reaches.
//!
//! `-b` (else `repack.writeBitmaps`, on by default in bare repositories)
//! writes a reachability bitmap for the pack of everything reachable, or
//! for the multi-pack index with `--write-midx`. Asked-for bitmaps (not
//! the bare default) make `repack.packKeptObjects` default to true, and a
//! bitmap that cannot be written (objects left out, or the pack split by
//! `--max-pack-size` / `pack.packSizeLimit`) is warned about; the bare
//! default gives up quietly. A pack written again under its old name loses
//! the `.bitmap` and `.rev` files this run does not write.
//!
//! `--filter=<spec>` writes the pack of everything reachable through a
//! `pack-objects --filter` child, like git, and with `-a` the objects
//! left out (those of the replaced packs not in the new pack) into a
//! second pack through `pack-objects --stdin-packs`, in the pack
//! directory or at `--filter-to`. `--drop-filtered` (only with
//! `blob:limit`, in a partial clone) leaves the large blobs of the
//! promisor packs out of the rewritten promisor pack instead; they can be
//! fetched again from the promisor remote. `--dry-run` lists them.
//!
//! `--max-pack-size` (else `pack.packSizeLimit`, at least 1 MiB) splits
//! the pack of what is reachable into several packs.

use std::collections::HashSet;
use std::io::Write;

use ferabido_hash::ObjectId;

use crate::housekeeping::reach::{self, BadRef, Walk};
use crate::housekeeping::{server_info, store};
use ferabido_porcelain::maintenance::repack;
use crate::messages::housekeeping as msg;
use crate::prelude::*;
use crate::repo::{self, Mode};

pub fn run(ctx: &mut Context, argv: &[String]) -> CmdResult {
    let all = Cell::new(false);
    let all_loosen = Cell::new(false);
    let cruft = Cell::new(false);
    let cruft_expiration: RefCell<Option<String>> = RefCell::new(None);
    let combine_cruft_below = Cell::new(u64::MAX);
    let max_cruft_size = Cell::new(u64::MAX);
    let max_pack_size = Cell::new(u64::MAX);
    let expire_to: RefCell<Option<String>> = RefCell::new(None);
    let geometric = Cell::new(0i32);
    let delete = Cell::new(false);
    let no_reuse_delta = Cell::new(false);
    let no_reuse_object = Cell::new(false);
    let no_server_info = Cell::new(false);
    let quiet = Cell::new(false);
    let local = Cell::new(false);
    let bitmap = Cell::new(-1);
    let islands = Cell::new(false);
    let unpack_unreachable: RefCell<Option<String>> = RefCell::new(None);
    let keep_unreachable = Cell::new(false);
    let window: RefCell<Option<String>> = RefCell::new(None);
    let window_memory: RefCell<Option<String>> = RefCell::new(None);
    let depth: RefCell<Option<String>> = RefCell::new(None);
    let threads: RefCell<Option<String>> = RefCell::new(None);
    let pack_kept = Cell::new(-1);
    let keep_packs: RefCell<Vec<String>> = RefCell::new(Vec::new());
    let path_walk = Cell::new(-1);
    let name_hash_version: RefCell<Option<String>> = RefCell::new(None);
    let write_midx: RefCell<Option<String>> = RefCell::new(None);
    let filters: RefCell<Vec<String>> = RefCell::new(Vec::new());
    let filter_to: RefCell<Option<String>> = RefCell::new(None);
    let drop_filtered = Cell::new(false);
    let dry_run = Cell::new(false);
    let mut parser = Parser::new(
        msg::REPACK_USAGE,
        vec![
            Opt::flag('a', None, &all, msg::REPACK_H_A),
            Opt::flag('A', None, &all_loosen, msg::REPACK_H_BIG_A),
            Opt::flag(None, "cruft", &cruft, msg::REPACK_H_CRUFT),
            Opt::string(
                None,
                "cruft-expiration",
                &cruft_expiration,
                "approxidate",
                msg::REPACK_H_CRUFT_EXPIRATION,
            ),
            Opt::unsigned(
                None,
                "combine-cruft-below-size",
                &combine_cruft_below,
                msg::REPACK_H_COMBINE_CRUFT,
            ),
            Opt::unsigned(None, "max-cruft-size", &max_cruft_size, msg::REPACK_H_MAX_CRUFT),
            Opt::flag('d', None, &delete, msg::REPACK_H_D),
            Opt::flag('f', None, &no_reuse_delta, msg::REPACK_H_F),
            Opt::flag('F', None, &no_reuse_object, msg::REPACK_H_BIG_F),
            Opt::string(
                None,
                "name-hash-version",
                &name_hash_version,
                "n",
                msg::REPACK_H_NAME_HASH,
            ),
            Opt::bool(None, "path-walk", &path_walk, msg::REPACK_H_PATH_WALK),
            Opt::flag('n', None, &no_server_info, msg::REPACK_H_N),
            Opt::flag('q', "quiet", &quiet, msg::REPACK_H_QUIET),
            Opt::flag('l', "local", &local, msg::REPACK_H_LOCAL),
            Opt::bool('b', "write-bitmap-index", &bitmap, msg::REPACK_H_BITMAP),
            Opt::flag('i', "delta-islands", &islands, msg::REPACK_H_ISLANDS),
            Opt::string(
                None,
                "unpack-unreachable",
                &unpack_unreachable,
                "approxidate",
                msg::REPACK_H_UNPACK_UNREACHABLE,
            ),
            Opt::flag('k', "keep-unreachable", &keep_unreachable, msg::REPACK_H_KEEP_UNREACHABLE),
            Opt::string(None, "window", &window, "n", msg::REPACK_H_WINDOW),
            Opt::string(
                None,
                "window-memory",
                &window_memory,
                "bytes",
                msg::REPACK_H_WINDOW_MEMORY,
            ),
            Opt::string(None, "depth", &depth, "n", msg::REPACK_H_DEPTH),
            Opt::string(None, "threads", &threads, "n", msg::REPACK_H_THREADS),
            Opt::unsigned(None, "max-pack-size", &max_pack_size, msg::REPACK_H_MAX_PACK_SIZE),
            Opt::callback(
                None,
                "filter",
                Some("args"),
                msg::REPACK_H_FILTER,
                |v: Option<&str>, unset: bool| -> Result<(), CallbackError> {
                    match (unset, v) {
                        (false, Some(v)) => filters.borrow_mut().push(v.to_owned()),
                        _ => filters.borrow_mut().clear(),
                    }
                    Ok(())
                },
            ),
            Opt::bool(None, "pack-kept-objects", &pack_kept, msg::REPACK_H_PACK_KEPT),
            Opt::string_list(None, "keep-pack", &keep_packs, "name", msg::REPACK_H_KEEP_PACK),
            Opt::integer('g', "geometric", &geometric, msg::REPACK_H_GEOMETRIC),
            Opt::callback(
                None,
                "write-midx",
                Some("mode"),
                msg::REPACK_H_WRITE_MIDX,
                |v: Option<&str>, unset: bool| -> Result<(), CallbackError> {
                    *write_midx.borrow_mut() = (!unset).then(|| v.unwrap_or("default").to_owned());
                    Ok(())
                },
            )
            .optional(None),
            // `-m` (no argument) is `--write-midx`; `-h` does not list it.
            Opt::callback('m', None, None, msg::REPACK_H_WRITE_MIDX, |_, _| {
                *write_midx.borrow_mut() = Some("default".to_owned());
                Ok(())
            })
            .noarg()
            .hidden(),
            Opt::string(None, "expire-to", &expire_to, "dir", msg::REPACK_H_EXPIRE_TO),
            Opt::string(None, "filter-to", &filter_to, "dir", msg::REPACK_H_FILTER_TO),
            Opt::flag(None, "drop-filtered", &drop_filtered, msg::REPACK_H_DROP_FILTERED),
            Opt::flag(None, "dry-run", &dry_run, msg::REPACK_H_DRY_RUN),
        ],
    );
    let _args = parser.parse(argv)?.args;
    drop(parser);
    let filters = filters.take();
    let filter_to = filter_to.take();
    let drop_filtered = drop_filtered.get();
    let drop_limit = check_filter_options(
        &filters,
        filter_to.is_some(),
        drop_filtered,
        dry_run.get(),
        all.get() || all_loosen.get() || cruft.get(),
        bitmap.get() == 1,
    )?;
    if keep_unreachable.get() && cruft.get() {
        return Err(Die::Fatal(msg::REPACK_KEEP_AND_CRUFT.into()));
    }
    if geometric.get() != 0 && (all.get() || all_loosen.get() || cruft.get()) {
        return Err(Die::Fatal(msg::REPACK_GEOMETRIC_AND_ALL.into()));
    }

    let setup = repo::setup(ctx, Mode::Required)?;
    let config = repo::load_config(ctx, &setup)?;
    let int_config = |key: &str| config.int(key).map_err(|e| Die::from_error(&e));
    let midx_split_factor = int_config("repack.midxsplitfactor")?.unwrap_or(2);
    if midx_split_factor < 2 {
        return Err(Die::Fatal(msg::midx_bad_split_factor(midx_split_factor)));
    }
    let midx_new_layer_threshold = int_config("repack.midxnewlayerthreshold")?.unwrap_or(8);
    if midx_new_layer_threshold < 1 {
        return Err(Die::Fatal(msg::midx_bad_layer_threshold(
            midx_new_layer_threshold,
        )));
    }
    if drop_filtered && !crate::promisor::has_remote(&config) {
        return Err(Die::Fatal(msg::REPACK_DROP_NEEDS_PROMISOR.into()));
    }
    let cruft = cruft.get();
    let all_loosen = all_loosen.get() && !cruft;
    let pack_everything = all.get() || all_loosen || cruft;
    // `-b`, else `repack.writeBitmaps` (`pack.writeBitmaps`), else true in
    // bare repositories.
    let configured_bitmaps = config
        .bool("repack.writebitmaps")
        .ok()
        .flatten()
        .or_else(|| config.bool("pack.writebitmaps").ok().flatten());
    let mut write_bitmaps = match bitmap.get() {
        -1 => configured_bitmaps
            .unwrap_or_else(|| setup.is_bare() && write_midx.borrow().is_none()),
        v => v > 0,
    };
    // Asked for by -b or the configuration, not just the default of a bare
    // repository: kept objects are packed too, and a bitmap that cannot be
    // written is warned about.
    let explicit_bitmaps = match bitmap.get() {
        -1 => configured_bitmaps == Some(true),
        v => v > 0,
    };
    // A bitmap setting from the configuration is quietly off with
    // --drop-filtered (an explicit -b was refused above).
    if drop_filtered {
        write_bitmaps = false;
    }
    if write_bitmaps && !pack_everything && write_midx.borrow().is_none() {
        if bitmap.get() == -1 && setup.is_bare() {
            write_bitmaps = false;
        } else {
            return Err(Die::Fatal(msg::REPACK_INCREMENTAL_BITMAP.into()));
        }
    }
    let delete = delete.get() || (drop_filtered && !dry_run.get());
    if delete && setup.format.precious_objects {
        return Err(Die::Fatal(msg::REPACK_PRECIOUS.into()));
    }
    let date_ctx = ferabido_date::DateContext::from_env();
    let unpack_expire = match unpack_unreachable.take() {
        Some(v) => Some(
            ferabido_date::parse_expiry_date(&v, &date_ctx)
                .map_err(|_| Die::Fatal(msg::malformed_expiration(&v)))?,
        ),
        None => None,
    };
    let mut opts = store::PackOptions::from_config(&config)?;
    // `--window`, `--window-memory` and `--threads` go to the pack-objects
    // that writes the pack.
    if let Some(v) = window.borrow().as_deref() {
        if let Ok(n) = ferabido_config::value::parse_int(v.as_bytes(), ferabido_config::value::IntWidth::I32) {
            opts.write.window = n.max(0) as usize;
        }
    }
    if let Some(v) = window_memory.borrow().as_deref() {
        if let Ok(n) = ferabido_config::value::parse_int(v.as_bytes(), ferabido_config::value::IntWidth::U64) {
            opts.write.window_memory = n.max(0) as u64;
        }
    }
    if let Some(v) = threads.borrow().as_deref() {
        if let Ok(n) = ferabido_config::value::parse_int(v.as_bytes(), ferabido_config::value::IntWidth::I32) {
            opts.write.threads = n.max(0) as usize;
        }
    }
    opts.write.reuse_delta = !no_reuse_delta.get() && !no_reuse_object.get();
    opts.write.reuse_object = !no_reuse_object.get();
    if let Some(d) = depth.borrow().as_deref() {
        let d: i64 = d.trim().parse().unwrap_or(50);
        opts.write.max_depth = d.clamp(0, i64::from(ferabido_pack::write::MAX_DEPTH)) as u32;
    }
    // `repack.packKeptObjects` defaults to true when bitmaps are asked for
    // (the default bitmaps of a bare repository leave kept packs alone).
    let pack_kept = match pack_kept.get() {
        -1 => config
            .bool("repack.packkeptobjects")
            .ok()
            .flatten()
            .unwrap_or(explicit_bitmaps && write_bitmaps && write_midx.borrow().is_none()),
        v => v > 0,
    };
    // `--max-pack-size`, else `pack.packSizeLimit`; at least 1 MiB.
    let size_limit = match max_pack_size.get() {
        u64::MAX => config
            .int64("pack.packsizelimit")
            .map_err(|e| Die::from_error(&e))?
            .filter(|&v| v > 0)
            .map(|v| v as u64),
        0 => None,
        v => Some(v),
    }
    .map(|v| v.max(1 << 20));
    let keep_names = keep_packs.take();

    let odb = repo::odb_with_config(&setup, &config)?;
    let kind = setup.format.object_format;
    let objects_dir = crate::odb_env::objects_dir(&setup.common_dir);
    let pack_dir = objects_dir.join("pack");
    let common = setup.absolute_common_dir();

    if geometric.get() != 0 {
        let midx_mode = write_midx.take();
        // `--write-midx=incremental`: only the packs of the tip layer take
        // part (and only with at least `repack.midxNewLayerThreshold` of
        // them), the deeper layers stay as they are.
        let layers = if midx_mode.as_deref() == Some("incremental") {
            let mut errors = Vec::new();
            ferabido_pack::midx::MidxChain::open(&pack_dir, kind, &mut errors)
                .ok()
                .flatten()
                .map(ferabido_pack::midx::MidxChain::into_layers)
        } else {
            None
        };
        let tip_takes_part = layers
            .as_ref()
            .and_then(|l| l.last())
            .is_none_or(|t| i64::from(t.num_packs()) >= midx_new_layer_threshold);
        let mut fixed = HashSet::new();
        if let Some(layers) = &layers {
            let n = layers.len();
            for l in &layers[..if tip_takes_part { n - 1 } else { n }] {
                fixed.extend(
                    l.pack_names()
                        .iter()
                        .map(|p| format!("{}.pack", p.strip_suffix(".idx").unwrap_or(p))),
                );
            }
        }
        // Object counts of the packs before the repack (`.idx` names).
        let counts_before: std::collections::HashMap<String, u64> = if layers.is_some() {
            store::local_packs(&odb, &keep_names)
                .iter()
                .filter(|p| !p.keep)
                .map(|p| {
                    let stem = p.file_name.strip_suffix(".pack").unwrap_or(&p.file_name);
                    (format!("{stem}.idx"), u64::from(p.pack.index().len()))
                })
                .collect()
        } else {
            Default::default()
        };
        let g = ferabido_porcelain::maintenance::geometric::Geometric {
            alternates: crate::odb_env::resolve_alternates(&objects_dir),
            factor: geometric.get().max(1) as u64,
            local: local.get(),
            pack_kept,
            delete,
            size_limit,
            fixed,
            keep_midx: layers.is_some(),
        };
        // `repack.midxMustContainCruft=false`: the reachable objects only
        // cruft packs have go into the new pack, and the cruft packs stay
        // out of the MIDX (unless the existing one has them).
        let exclude_cruft = midx_mode.is_some()
            && !config
                .bool("repack.midxmustcontaincruft")
                .ok()
                .flatten()
                .unwrap_or(true);
        let mut rescue = Vec::new();
        let mut cruft_idx: Vec<std::path::PathBuf> = Vec::new();
        let mut old_midx = HashSet::new();
        if exclude_cruft {
            let local_packs = store::local_packs(&odb, &keep_names);
            old_midx = existing_midx_packs(&pack_dir, kind);
            cruft_idx = local_packs
                .iter()
                .filter(|p| p.pack.is_cruft())
                .map(|p| p.base().with_extension("idx"))
                .collect();
            rescue = cruft_only_reachable(&setup, &odb, &objects_dir, &local_packs)?;
        }
        let ferabido_porcelain::maintenance::geometric::GeometricOutcome {
            preferred,
            redundant,
            wrote,
        } = g.run(&odb, &pack_dir, &objects_dir, &keep_names, &opts, &rescue)?;
        if !wrote && !quiet.get() {
            let mut out = ferabido_fs::stdio::stdout().lock();
            let _ = writeln!(out, "{}", msg::REPACK_NOTHING_NEW);
        }
        // The cruft packs left (one whose objects were all rescued may now
        // be the new pack).
        let mut midx_drop: std::collections::BTreeSet<String> = cruft_idx
            .iter()
            .filter(|p| p.with_extension("mtimes").exists())
            .filter_map(|p| p.file_name().map(|n| n.to_string_lossy().into_owned()))
            .filter(|n| !old_midx.contains(n))
            .collect();
        let rolled: HashSet<String> = redundant.iter().cloned().collect();
        midx_drop.extend(redundant);
        if delete {
            store::remove_pack_garbage(&pack_dir);
            let packs_now = store::local_packs(&odb, &keep_names);
            store::prune_packed(&objects_dir, &objects_dir, kind, &packs_now, false, &mut |_| {})?;
        }
        // With -l, the objects of an alternate are not in the MIDX: a bitmap
        // would not cover everything.
        let mut midx_bitmap = write_bitmaps;
        if midx_bitmap
            && midx_mode.is_some()
            && local.get()
            && !crate::odb_env::resolve_alternates(&objects_dir).is_empty()
        {
            eprintln!(
                "warning: {}",
                crate::messages::pack_objects::BITMAP_DISABLED_NOT_PACKED
            );
            midx_bitmap = false;
        }
        if let Some(layers) = layers {
            let plan = LayerPlan {
                layers,
                tip_takes_part,
                counts_before,
                rolled,
                drop: midx_drop,
                split_factor: midx_split_factor as u64,
            };
            plan.write(&setup, &config, &pack_dir, midx_bitmap, quiet.get())?;
            update_server_info(&setup, &config, &odb, &keep_names, no_server_info.get(), &opts);
            return Ok(0);
        }
        write_midx_after(
            ctx,
            &setup,
            &config,
            midx_mode,
            &pack_dir,
            midx_bitmap,
            quiet.get(),
            MidxChoice {
                preferred,
                drop: midx_drop,
            },
        )?;
        update_server_info(&setup, &config, &odb, &keep_names, no_server_info.get(), &opts);
        return Ok(0);
    }

    let packs = store::local_packs(&odb, &keep_names);
    let dropped: HashSet<ObjectId> = match drop_limit {
        Some(limit) => {
            let candidates = drop_candidates(&odb, &packs, limit);
            if !setup.is_bare() {
                check_drop_safe(&setup, &candidates)?;
            }
            if dry_run.get() {
                let mut out = ferabido_fs::stdio::stdout().lock();
                for id in &candidates {
                    let _ = writeln!(out, "{}", id.to_hex());
                }
                return Ok(0);
            }
            candidates.into_iter().collect()
        }
        None => HashSet::new(),
    };
    // What is reachable, and what goes into the new pack. Promisor
    // objects are left to the promisor packs.
    let partial = crate::promisor::has_remote(&config);
    let mut selection = repack::select(
        &crate::housekeeping::sources(&setup),
        &odb,
        &objects_dir,
        packs,
        &opts,
        &repack::SelectOptions {
            dropped: &dropped,
            pack_kept,
            local: local.get(),
            pack_everything,
            keep_unreachable: keep_unreachable.get(),
            partial,
            check_closure: partial
                && write_bitmaps
                && write_midx.borrow().is_none()
                && pack_everything,
        },
        &crate::callbacks::stderr_sink(),
    )?;
    // What the walk marked is needed again only to loosen what is not
    // reachable; it is a large table to keep through the pack and bitmap.
    if !(delete && pack_everything && all_loosen && !keep_unreachable.get()) {
        selection.walk.seen = Default::default();
    }
    let packs = &selection.packs;
    let walk = &selection.walk;
    let chosen = selection.chosen();
    let promisor_name = selection.promisor_pack.clone();
    let mut ordered =
        ferabido_pack::write::pack_order_tagged(chosen, &selection.tag_targets(&odb), &selection.tagged);
    if opts.write.window > 0 && opts.write.max_depth > 0 {
        crate::housekeeping::delta_attr::mark(ctx, &setup, &odb, kind, &mut ordered)?;
    }
    // `--path-walk`, `pack.usePathWalk`: as pack-objects does.
    let path_walk = match path_walk.get() {
        -1 => super::pack_objects::use_path_walk(&config),
        v => v > 0,
    };
    if path_walk {
        opts.write.path_groups =
            Some(super::pack_objects::path_groups(&odb, kind, &ordered, &[])?);
    }
    if islands.get() {
        opts.write.islands = super::pack_objects::delta_island_sets(&setup, &config, &odb, kind)?;
    }
    // With --filter, pack-objects writes the pack(s) (and its bitmap).
    let filtered = !filters.is_empty() && !drop_filtered;
    let new_packs = if filtered {
        Vec::new()
    } else {
        // The packs are written in this process; trace2 shows them as
        // git's `pack-objects` child.
        let mut child_argv: Vec<String> = vec!["pack-objects".into()];
        if let Some(v) = name_hash_version.borrow().as_deref() {
            child_argv.push(format!("--name-hash-version={v}"));
        }
        child_argv.push("--delta-base-offset".into());
        child_argv.push(
            pack_dir
                .join(format!(".tmp-{}-pack", std::process::id()))
                .display()
                .to_string(),
        );
        child_argv.push("--non-empty".into());
        if pack_everything {
            child_argv.extend(["--all", "--reflog", "--indexed-objects"].map(String::from));
        }
        let traced = ferabido_trace::trace2::child_start(
            Default::default(),
            &ferabido_trace::trace2::git_argv(&child_argv),
        );
        let written = store::write_packs(&odb, &pack_dir, &ordered, &opts, size_limit);
        if let Some(t) = traced {
            t.exit(i64::from(std::process::id()), i32::from(written.is_err()));
        }
        written?
    };
    // The pack order is not needed any more (the bitmap follows).
    drop(ordered);
    let mut filter_names: Vec<String> = Vec::new();
    if filtered {
        let job = FilterJob {
            ctx,
            setup: &setup,
            config: &config,
            local: local.get(),
            quiet: quiet.get(),
            pack_kept,
            window: window.borrow().clone(),
            window_memory: window_memory.borrow().clone(),
            depth: depth.borrow().clone(),
            threads: threads.borrow().clone(),
            max_pack_size: (max_pack_size.get() != u64::MAX).then_some(max_pack_size.get()),
        };
        let mut keep: Vec<String> = keep_names.clone();
        if partial {
            // Promisor objects stay in the promisor pack.
            keep.extend(
                store::local_packs(&odb, &keep_names)
                    .iter()
                    .filter(|p| p.pack.is_promisor())
                    .map(|p| p.file_name.clone()),
            );
        }
        let bitmap_arg = (write_bitmaps && pack_everything && write_midx.borrow().is_none())
            .then_some(bitmap.get() == 1);
        let hashes = job.write_reachable(
            &pack_dir.join("pack"),
            pack_everything,
            &keep,
            bitmap_arg,
            &filters,
        )?;
        filter_names = hashes.iter().map(|h| format!("pack-{h}.pack")).collect();
    }
    // A pack that leaves out reachable objects (kept or non-local ones)
    // gets no bitmap, nor do packs split by the size limit; git disables it
    // quietly unless bitmaps were asked for.
    // With -l, an alternate's objects stay out of the pack, even when it has
    // none yet (and it may gain some later).
    let complete = chosen.len() >= walk.listed.len()
        && !(local.get() && !crate::odb_env::resolve_alternates(&objects_dir).is_empty());
    let pack_bitmap = !filtered && write_bitmaps && write_midx.borrow().is_none();
    if pack_bitmap && explicit_bitmaps {
        if !complete {
            eprintln!(
                "warning: {}",
                crate::messages::pack_objects::BITMAP_DISABLED_NOT_PACKED
            );
        } else if new_packs.len() > 1 {
            eprintln!("warning: {}", crate::messages::pack_objects::BITMAP_DISABLED_SPLIT);
        }
    }
    let mut bitmap_written = false;
    if let [sum] = new_packs.as_slice()
        && pack_bitmap
        && complete
    {
        bitmap_written = true;
        let walk_commits: Vec<ObjectId> = chosen
            .iter()
            .filter(|o| o.kind == ferabido_object::ObjectKind::Commit)
            .map(|o| o.id)
            .collect();
        let idx = pack_dir.join(format!("pack-{}.idx", sum.to_hex()));
        // The walk named the objects of the trees as the bitmap does,
        // unless objects outside the walk were added.
        let names = walk
            .exact_bitmap_names()
            .filter(|_| chosen.len() == walk.listed.len());
        let mut given = names.map(|n| {
            walk.listed
                .iter()
                .zip(n)
                .filter(|(_, h)| **h != 0)
                .map(|(o, h)| (o.id, *h))
        });
        crate::bitmaps::write_for_pack(
            &setup,
            &config,
            &odb,
            &idx,
            &walk_commits,
            given
                .as_mut()
                .map(|g| g as &mut dyn Iterator<Item = (ObjectId, u32)>),
            !quiet.get() && crate::callbacks::stderr_is_terminal(),
        )?;
    }
    // A pack written again under its old name keeps only the files this run
    // writes: a `.bitmap` or `.rev` from before goes.
    repack::drop_stale_companions(&pack_dir, &new_packs, bitmap_written, opts.rev);
    if new_packs.is_empty() && filter_names.is_empty() && !quiet.get() {
        let mut out = ferabido_fs::stdio::stdout().lock();
        let _ = writeln!(out, "{}", msg::REPACK_NOTHING_NEW);
    }
    let mut new_names: Vec<String> = new_packs
        .iter()
        .map(|c| format!("pack-{}.pack", c.to_hex()))
        .collect();
    new_names.extend(promisor_name);
    new_names.extend(filter_names);
    if filtered && pack_everything {
        // What the filter left out of the replaced packs goes into a pack
        // of its own.
        let mut input = String::new();
        for p in packs {
            if new_names.contains(&p.file_name) {
                continue;
            }
            if (p.keep && !pack_kept) || p.pack.is_promisor() {
                input.push('^');
            }
            input.push_str(&p.file_name);
            input.push('\n');
        }
        for n in &new_names {
            input.push('^');
            input.push_str(n);
            input.push('\n');
        }
        let base = match &filter_to {
            Some(dir) => std::path::PathBuf::from(dir),
            None => pack_dir.join("pack"),
        };
        let job = FilterJob {
            ctx,
            setup: &setup,
            config: &config,
            local: local.get(),
            quiet: quiet.get(),
            pack_kept,
            window: window.borrow().clone(),
            window_memory: window_memory.borrow().clone(),
            depth: depth.borrow().clone(),
            threads: threads.borrow().clone(),
            max_pack_size: (max_pack_size.get() != u64::MAX).then_some(max_pack_size.get()),
        };
        let hashes = job.write_left_out(&base, &input)?;
        if filter_to.is_none() {
            new_names.extend(hashes.iter().map(|h| format!("pack-{h}.pack")));
        }
    }
    let new_ids: HashSet<ObjectId> = chosen.iter().map(|o| o.id).collect();

    // The packs to replace: all but the kept ones (and, with
    // --combine-cruft-below-size, the large cruft packs).
    let mut replaced: Vec<&store::LocalPack> = packs
        .iter()
        .filter(|p| !p.keep && !new_names.contains(&p.file_name))
        .collect();
    if cruft {
        let size = |p: &store::LocalPack| std::fs::metadata(p.pack.path()).map_or(0, |m| m.len());
        let combine = combine_cruft_below.get();
        replaced.retain(|p| !(combine != u64::MAX && p.pack.is_cruft() && size(p) >= combine));
        let job = CruftJob {
            ctx,
            setup: &setup,
            config: &config,
            local: local.get(),
            quiet: quiet.get(),
            window: window.borrow().clone(),
            window_memory: window_memory.borrow().clone(),
            depth: depth.borrow().clone(),
            threads: threads.borrow().clone(),
            max_size: [max_cruft_size.get(), max_pack_size.get()]
                .into_iter()
                .find(|&v| v != u64::MAX),
        };
        let fresh = store::local_packs(&odb, &keep_names);
        let replaced_names: Vec<&str> = replaced.iter().map(|p| p.file_name.as_str()).collect();
        let written = job.write(
            &fresh,
            &replaced_names,
            &pack_dir.join("pack"),
            cruft_expiration.borrow().as_deref(),
        )?;
        new_names.extend(written.iter().map(|c| format!("pack-{c}.pack")));
        if let (Some(dir), true) = (expire_to.borrow().as_deref(), delete) {
            // The objects that the expiration dropped: everything of the
            // replaced packs that no staying pack has.
            let fresh = store::local_packs(&odb, &keep_names);
            let replaced_names: Vec<&str> = replaced
                .iter()
                .map(|p| p.file_name.as_str())
                .filter(|n| !new_names.iter().any(|m| m == n))
                .collect();
            job.write(&fresh, &replaced_names, std::path::Path::new(dir), None)?;
        }
        replaced.retain(|p| !new_names.contains(&p.file_name));
    }

    if delete {
        if pack_everything {
            if all_loosen && !keep_unreachable.get() {
                let hooked = crate::housekeeping::recent_objects_hook(&config, &odb)?;
                let loosened = repack::loosen_unreachable(
                    &odb,
                    &selection,
                    &repack::Loosen {
                        replaced: &replaced,
                        new_ids: &new_ids,
                        expire: unpack_expire,
                        recent: &hooked,
                        common: &common,
                    },
                )?;
                // As git's pack-objects child reports it.
                ferabido_trace::trace2::data(
                    "pack-objects",
                    "loosen_unused_packed_objects/loosened",
                    &loosened.to_string(),
                    true,
                );
            }
            repack::delete_replaced(&pack_dir, kind, &replaced);
        }
        store::remove_pack_garbage(&pack_dir);
        let packs_now = store::local_packs(&odb, &keep_names);
        store::prune_packed(&objects_dir, &objects_dir, kind, &packs_now, false, &mut |_| {})?;
        if pack_everything {
            // Commits dropped with the old packs leave `.git/shallow`.
            let fresh = repo::odb_with_config(&setup, &config)?;
            reach::prune_shallow(&fresh, &common, kind);
        }
    }

    write_midx_after(
        ctx,
        &setup,
        &config,
        write_midx.take(),
        &pack_dir,
        write_bitmaps,
        quiet.get(),
        MidxChoice::default(),
    )?;
    update_server_info(&setup, &config, &odb, &keep_names, no_server_info.get(), &opts);
    Ok(0)
}

/// What `--geometric` decides about the MIDX it writes.
#[derive(Default)]
struct MidxChoice {
    /// The preferred pack (`.pack` name): the largest one of the
    /// progression.
    preferred: Option<String>,
    /// `.idx` names left out (cruft packs, `repack.midxMustContainCruft`).
    drop: std::collections::BTreeSet<String>,
}

/// `--geometric --write-midx=incremental`: the new tip layer and the
/// compaction of the chain below it.
///
/// The new layer holds the packs that are in no layer that stays (the
/// written ones, those not indexed yet and, when some of its packs were
/// rolled up, what is left of the old tip). Going down from the tip, a
/// layer is merged into the one above while the objects accumulated above
/// are at least `1/repack.midxSplitFactor` of its own (integer division);
/// for the new layer only the packs that existed before count, not the
/// pack of the loose objects. Below the first layer that stays, the same
/// rule groups the older layers, and each group of several is compacted.
struct LayerPlan {
    /// The chain before the repack, base first.
    layers: Vec<ferabido_pack::midx::MultiPackIndex>,
    /// Whether the packs of the tip layer took part in the repack.
    tip_takes_part: bool,
    /// Object counts of the (not kept) packs before the repack, by `.idx`.
    counts_before: std::collections::HashMap<String, u64>,
    /// The packs rolled up (`.idx` names).
    rolled: HashSet<String>,
    /// `.idx` names left out of the MIDX.
    drop: std::collections::BTreeSet<String>,
    split_factor: u64,
}

impl LayerPlan {
    fn write(
        self,
        setup: &ferabido_repo::Setup,
        config: &ferabido_config::ConfigSet,
        pack_dir: &std::path::Path,
        bitmap: bool,
        quiet: bool,
    ) -> Result<(), Die> {
        use ferabido_pack::midx::write as mw;
        let kind = setup.format.object_format;
        let map_err = |e| match e {
            mw::WriteError::Error(m) => Die::Error(m, 255),
            mw::WriteError::Fatal(m) => Die::Fatal(m),
        };
        let layers = &self.layers;
        // A tip layer that lost packs to the roll-up is replaced.
        let tip_replaced = self.tip_takes_part
            && layers
                .last()
                .is_some_and(|t| t.pack_names().iter().any(|n| self.rolled.contains(n)));
        let staying = layers.len() - usize::from(tip_replaced);
        let in_layers = |upto: usize, name: &str| layers[..upto].iter().any(|l| l.contains_pack(name));
        let kept = |name: &str| pack_dir.join(name).with_extension("keep").exists();
        let new_packs: std::collections::BTreeSet<String> = mw::idx_names(pack_dir)
            .into_iter()
            .filter(|n| !kept(n) && !self.drop.contains(n) && !in_layers(staying, n))
            .collect();
        let mut acc: u64 = self
            .counts_before
            .iter()
            .filter(|(n, _)| !in_layers(staying, n))
            .filter(|(n, _)| new_packs.contains(*n) || self.rolled.contains(*n))
            .map(|(_, c)| c)
            .sum();
        let f = self.split_factor.max(1);
        let size = |i: usize| u64::from(layers[i].len());
        // The layers the new one absorbs.
        let mut absorbed = staying;
        while absorbed > 0 && acc >= size(absorbed - 1) / f {
            acc += size(absorbed - 1);
            absorbed -= 1;
        }
        let mut chain: Vec<ObjectId> = Vec::new();
        // The older layers, in groups (base first).
        let mut groups: Vec<std::ops::Range<usize>> = Vec::new();
        let mut top = absorbed;
        while top > 0 {
            let mut lo = top - 1;
            let mut sum = size(lo);
            while lo > 0 && sum >= size(lo - 1) / f {
                lo -= 1;
                sum += size(lo);
            }
            groups.push(lo..top);
            top = lo;
        }
        groups.reverse();
        for g in &groups {
            if g.len() == 1 {
                chain.push(layers[g.start].checksum());
                continue;
            }
            let bytes = mw::compact_bytes(kind, &layers[g.clone()]).map_err(map_err)?;
            let sum = ObjectId::from_bytes(kind, &bytes[bytes.len() - kind.byte_len()..])
                .map_err(|e| Die::from_error(&e))?;
            mw::write_file(
                &ferabido_pack::midx::layer_path(pack_dir, &sum),
                &bytes,
                config.shared_repository(),
            )
            .map_err(map_err)?;
            chain.push(sum);
        }
        let staying = absorbed;
        let mut only: std::collections::BTreeSet<String> = new_packs;
        let mut preferred: Option<(u64, String)> = None;
        for l in &layers[staying..] {
            for n in l.pack_names() {
                if kept(n) || self.drop.contains(n) || !pack_dir.join(n).exists() {
                    continue;
                }
                only.insert(n.clone());
                // The largest pack of the absorbed layers is preferred.
                let c = self.counts_before.get(n).copied().unwrap_or(0);
                if preferred.as_ref().is_none_or(|(best, _)| c > *best) {
                    preferred = Some((c, n.clone()));
                }
            }
        }
        if !only.is_empty() {
            let opts = mw::WriteOptions {
                version: match config.int("midx.version").ok().flatten() {
                    Some(2) => 2,
                    _ => 1,
                },
                bitmap,
                incremental: true,
                no_chain_file: true,
                base: Some((staying > 0).then(|| layers[staying - 1].checksum().to_hex())),
                progress: crate::callbacks::meters(!quiet && crate::callbacks::stderr_is_terminal()),
                only: Some(only),
                preferred: preferred.map(|(_, n)| n),
                drop: self.drop.clone(),
                ..Default::default()
            };
            let display = pack_dir.display().to_string();
            let mut notice = |n: ferabido_pack::Notice<'_>| eprintln!("{n}");
            let outcome = mw::write(
                pack_dir,
                &display,
                kind,
                &opts,
                config.shared_repository(),
                &mut notice,
            )
            .map_err(map_err)?;
            chain.extend(outcome.written);
        }
        let unchanged = chain.len() == layers.len()
            && chain.iter().zip(layers).all(|(c, l)| *c == l.checksum());
        if chain.is_empty() {
            store::remove_multi_pack_index(pack_dir);
        } else if !unchanged || !pack_dir.join(ferabido_pack::midx::CHAIN_DIR).exists() {
            mw::write_chain(pack_dir, &chain, config.shared_repository()).map_err(map_err)?;
        }
        Ok(())
    }
}

/// The `.idx` names in the existing (non-incremental) MIDX of `pack_dir`.
fn existing_midx_packs(pack_dir: &std::path::Path, kind: ferabido_hash::HashKind) -> HashSet<String> {
    let mut errors = Vec::new();
    match ferabido_pack::midx::MultiPackIndex::open(pack_dir.join("multi-pack-index"), kind, &mut errors)
    {
        Ok(Some(m)) => m.pack_names().iter().cloned().collect(),
        _ => HashSet::new(),
    }
}

/// The reachable objects that only cruft packs have (no other local pack,
/// not loose).
fn cruft_only_reachable(
    setup: &ferabido_repo::Setup,
    odb: &ferabido_odb::ObjectDatabase,
    objects_dir: &std::path::Path,
    local_packs: &[store::LocalPack],
) -> Result<Vec<ObjectId>, Die> {
    if !local_packs.iter().any(|p| p.pack.is_cruft()) {
        return Ok(Vec::new());
    }
    let kind = odb.hash_kind();
    let common = setup.absolute_common_dir();
    let mut walk = Walk::new(odb, reach::shallow_commits(&common, kind));
    let roots = reach::roots(&crate::housekeeping::sources(setup), odb).map_err(|e| match e {
        BadRef::Unparsable(n) | BadRef::Missing(n) => Die::Fatal(msg::bad_object(&n)),
    })?;
    let strict: Vec<ObjectId> = roots.refs.iter().map(|(_, id)| *id).collect();
    walk.walk(&strict, false)?;
    walk.set_tip_names(roots.names.clone());
    walk.walk(&roots.weak, true)?;
    let loose: HashSet<ObjectId> = store::loose_objects(objects_dir, kind)
        .into_iter()
        .map(|(id, _, _)| id)
        .collect();
    let mut out: Vec<ObjectId> = walk
        .listed
        .iter()
        .map(|o| o.id)
        .filter(|id| {
            !loose.contains(id)
                && !local_packs
                    .iter()
                    .any(|p| !p.pack.is_cruft() && p.pack.contains(id))
                && local_packs
                    .iter()
                    .any(|p| p.pack.is_cruft() && p.pack.contains(id))
        })
        .collect();
    out.sort();
    Ok(out)
}

/// `--write-midx[=<mode>]`: write the multi-pack index of the packs left,
/// with its bitmap when bitmaps are written.
#[allow(clippy::too_many_arguments)]
fn write_midx_after(
    ctx: &Context,
    setup: &ferabido_repo::Setup,
    config: &ferabido_config::ConfigSet,
    mode: Option<String>,
    pack_dir: &std::path::Path,
    bitmap: bool,
    quiet: bool,
    choice: MidxChoice,
) -> Result<(), Die> {
    let Some(mode) = mode else {
        return Ok(());
    };
    let kind = setup.format.object_format;
    // Without packs there is nothing to index: git's repack says nothing
    // then (`multi-pack-index write` itself reports an error).
    if ferabido_pack::PackSet::open(pack_dir, kind).packs().is_empty() {
        return Ok(());
    }
    let opts = ferabido_pack::midx::write::WriteOptions {
        version: match config.int("midx.version").ok().flatten() {
            Some(2) => 2,
            _ => 1,
        },
        bitmap,
        incremental: mode == "incremental",
        progress: crate::callbacks::meters(!quiet && crate::callbacks::stderr_is_terminal()),
        // A new incremental layer leaves out kept packs.
        only: (mode == "incremental")
            .then(|| {
                ferabido_pack::midx::write::idx_names(pack_dir)
                    .into_iter()
                    .filter(|n| !pack_dir.join(n).with_extension("keep").exists())
                    .collect()
            }),
        preferred: choice.preferred,
        drop: choice.drop,
        ..Default::default()
    };
    let display = pack_dir.display().to_string();
    let hashes = if opts.bitmap {
        crate::bitmaps::existing_name_hashes(pack_dir, kind)
    } else {
        Default::default()
    };
    let mut notice = |n: ferabido_pack::Notice<'_>| eprintln!("{n}");
    let outcome =
        ferabido_pack::midx::write::write(
            pack_dir,
            &display,
            kind,
            &opts,
            config.shared_repository(),
            &mut notice,
        )
        .map_err(|e| match e {
            ferabido_pack::midx::write::WriteError::Error(m) => Die::Error(m, 255),
            ferabido_pack::midx::write::WriteError::Fatal(m) => Die::Fatal(m),
        })?;
    if opts.bitmap
        && let Some(sum) = outcome.written
    {
        let chain = opts.incremental.then(|| crate::bitmaps::ChainLayer {
            layer: sum,
            base: &outcome.base_layers,
        });
        crate::bitmaps::write_for_midx(ctx, setup, config, pack_dir, &hashes, None, chain)?;
        // The index's bitmap covers what the packs' own bitmaps did.
        if !opts.incremental {
            remove_pack_bitmaps(pack_dir);
        }
    }
    Ok(())
}

/// Remove the `.bitmap` files of single packs.
fn remove_pack_bitmaps(pack_dir: &std::path::Path) {
    let Ok(rd) = std::fs::read_dir(pack_dir) else {
        return;
    };
    for e in rd.flatten() {
        let name = e.file_name();
        let name = name.to_string_lossy();
        if name.starts_with("pack-") && name.ends_with(".bitmap") {
            let _ = std::fs::remove_file(e.path());
        }
    }
}

/// `update-server-info` unless `-n` or `repack.updateServerInfo=false`.
fn update_server_info(
    setup: &ferabido_repo::Setup,
    config: &ferabido_config::ConfigSet,
    odb: &ferabido_odb::ObjectDatabase,
    keep_names: &[String],
    no_server_info: bool,
    opts: &store::PackOptions,
) {
    let update_info = !no_server_info
        && config
            .bool("repack.updateserverinfo")
            .ok()
            .flatten()
            .unwrap_or(true);
    if update_info {
        let packs_now = store::local_packs(odb, keep_names);
        let objects = crate::odb_env::objects_dir(&setup.common_dir);
        let _ = server_info::update(
            setup,
            &objects,
            odb,
            &packs_now,
            opts.shared,
            false,
            &crate::callbacks::stderr_sink(),
        );
    }
}

/// Check the options of `--filter`, `--filter-to`, `--drop-filtered`
/// and `--dry-run`, in git's order. Returns the size limit of
/// `--drop-filtered`.
fn check_filter_options(
    filters: &[String],
    filter_to: bool,
    drop: bool,
    dry_run: bool,
    all: bool,
    explicit_bitmap: bool,
) -> Result<Option<u64>, Die> {
    let fatal = |m: &str| Err(Die::Fatal(m.to_owned()));
    if drop && filters.is_empty() {
        return fatal(msg::REPACK_DROP_NEEDS_FILTER);
    }
    if dry_run && !drop {
        return fatal(msg::REPACK_DRY_RUN_NEEDS_DROP);
    }
    if drop && filter_to {
        return fatal(msg::REPACK_DROP_AND_FILTER_TO);
    }
    if drop && !all {
        return fatal(msg::REPACK_DROP_NEEDS_ALL);
    }
    if drop && explicit_bitmap {
        return fatal(msg::REPACK_DROP_AND_BITMAP);
    }
    if filter_to && filters.is_empty() {
        return fatal(msg::REPACK_FILTER_TO_NEEDS_FILTER);
    }
    let parsed = crate::promisor::parse_filters(filters)?;
    if !drop {
        return Ok(None);
    }
    match parsed {
        Some((ferabido_pack::write::ObjectFilter::BlobLimit(n), _)) => Ok(Some(n)),
        _ => fatal(msg::REPACK_DROP_ONLY_BLOB_LIMIT),
    }
}

/// The objects `--drop-filtered` drops: the blobs of the promisor packs
/// of at least `limit` bytes, in pack order.
fn drop_candidates(
    odb: &ferabido_odb::ObjectDatabase,
    packs: &[store::LocalPack],
    limit: u64,
) -> Vec<ObjectId> {
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    for p in packs.iter().filter(|p| !p.keep && p.pack.is_promisor()) {
        let index = p.pack.index();
        let mut by_offset: Vec<(u64, u32)> = (0..index.len())
            .filter_map(|pos| index.offset_at(pos).ok().map(|off| (off, pos)))
            .collect();
        by_offset.sort_unstable();
        for (_, pos) in by_offset {
            let id = index.id_at(pos);
            let Ok(Some(h)) = odb.header(&id) else {
                continue;
            };
            if h.kind == ferabido_object::ObjectKind::Blob && h.size >= limit && seen.insert(id) {
                out.push(id);
            }
        }
    }
    out
}

/// In a repository with a worktree, `--drop-filtered` refuses to run
/// while an operation is in progress, and to drop a blob the index names.
fn check_drop_safe(setup: &ferabido_repo::Setup, candidates: &[ObjectId]) -> Result<(), Die> {
    let dir = &setup.git_dir;
    let busy = dir.join("MERGE_HEAD").is_file()
        || dir.join("rebase-apply").is_dir()
        || dir.join("rebase-merge").is_dir()
        || ferabido_refs::root_ref_exists(dir, "CHERRY_PICK_HEAD")
        || ferabido_refs::root_ref_exists(dir, "REVERT_HEAD")
        || dir.join("BISECT_LOG").is_file();
    if busy {
        return Err(Die::Fatal(msg::REPACK_DROP_IN_PROGRESS.into()));
    }
    if candidates.is_empty() {
        return Ok(());
    }
    let wanted: HashSet<&ObjectId> = candidates.iter().collect();
    let index = crate::sparse_index::read_file(
        crate::index_config::index_path(dir),
        setup.format.object_format,
        &ferabido_index::ReadOptions::default(),
    );
    if let Ok(index) = index
        && let Some(e) = index.entries().iter().find(|e| wanted.contains(&e.id))
    {
        return Err(Die::Fatal(msg::repack_drop_in_index(
            &String::from_utf8_lossy(e.path()),
            &e.id.to_hex(),
        )));
    }
    Ok(())
}

/// The `pack-objects` children of `--filter`.
struct FilterJob<'a> {
    ctx: &'a Context,
    setup: &'a ferabido_repo::Setup,
    config: &'a ferabido_config::ConfigSet,
    local: bool,
    quiet: bool,
    pack_kept: bool,
    window: Option<String>,
    window_memory: Option<String>,
    depth: Option<String>,
    threads: Option<String>,
    max_pack_size: Option<u64>,
}

impl FilterJob<'_> {
    /// The options both children get, up to the base name.
    fn common(&self, base: &std::path::Path) -> Vec<String> {
        let mut args: Vec<String> = Vec::new();
        if let Some(n) = self.max_pack_size {
            args.push(format!("--max-pack-size={n}"));
        }
        if self.local {
            args.push("--local".into());
        }
        if self.quiet {
            args.push("--quiet".into());
        }
        if self
            .config
            .bool("repack.usedeltabaseoffset")
            .ok()
            .flatten()
            .unwrap_or(true)
        {
            args.push("--delta-base-offset".into());
        }
        if !self.pack_kept {
            args.push("--honor-pack-keep".into());
        }
        for (opt, given) in [
            ("window", &self.window),
            ("window-memory", &self.window_memory),
            ("depth", &self.depth),
            ("threads", &self.threads),
        ] {
            if let Some(v) = given {
                args.push(format!("--{opt}={v}"));
            }
        }
        args.push(base.display().to_string());
        args
    }

    /// The pack of what is reachable, filtered. `bitmap`: `Some(true)`
    /// for `-b`, `Some(false)` for a bitmap by configuration.
    fn write_reachable(
        &self,
        base: &std::path::Path,
        all: bool,
        keep: &[String],
        bitmap: Option<bool>,
        filters: &[String],
    ) -> Result<Vec<String>, Die> {
        let mut args = self.common(base);
        for a in ["--keep-true-parents", "--non-empty", "--all", "--reflog", "--indexed-objects"] {
            args.push(a.into());
        }
        if !all {
            args.push("--unpacked".into());
            args.push("--incremental".into());
        }
        for k in keep {
            args.push(format!("--keep-pack={k}"));
        }
        match bitmap {
            Some(true) => args.push("--write-bitmap-index".into()),
            Some(false) => args.push("--write-bitmap-index-quiet".into()),
            None => {}
        }
        for f in filters {
            args.push(format!("--filter={f}"));
        }
        crate::housekeeping::run_pack_objects(self.ctx, self.setup, &args, "")
    }

    /// The pack of the objects of the packs named in `input` (the
    /// `--stdin-packs` list) that the filtered pack left out.
    fn write_left_out(&self, base: &std::path::Path, input: &str) -> Result<Vec<String>, Die> {
        let mut args = self.common(base);
        args.push("--stdin-packs".into());
        crate::housekeeping::run_pack_objects(self.ctx, self.setup, &args, input)
    }
}

/// Writing cruft packs through `pack-objects --cruft`.
struct CruftJob<'a> {
    ctx: &'a Context,
    setup: &'a ferabido_repo::Setup,
    config: &'a ferabido_config::ConfigSet,
    local: bool,
    quiet: bool,
    window: Option<String>,
    window_memory: Option<String>,
    depth: Option<String>,
    threads: Option<String>,
    max_size: Option<u64>,
}

impl CruftJob<'_> {
    /// Write the cruft pack(s) for `packs` of which `replaced` are about
    /// to go, to `<base>-<hash>.pack`. Returns the new packs' hashes.
    fn write(
        &self,
        packs: &[store::LocalPack],
        replaced: &[&str],
        base: &std::path::Path,
        expiration: Option<&str>,
    ) -> Result<Vec<String>, Die> {
        let mut args: Vec<String> = Vec::new();
        if let Some(n) = self.max_size {
            args.push(format!("--max-pack-size={n}"));
        }
        if self.local {
            args.push("--local".into());
        }
        if self
            .config
            .bool("repack.usedeltabaseoffset")
            .ok()
            .flatten()
            .unwrap_or(true)
        {
            args.push("--delta-base-offset".into());
        }
        args.push("--honor-pack-keep".into());
        // repack.cruft* override the command line, which overrides pack.*.
        let pick = |key: &str, given: &Option<String>| -> Option<String> {
            self.config
                .string(key)
                .ok()
                .flatten()
                .map(|v| v.to_string())
                .or_else(|| given.clone())
        };
        for (opt, key, given) in [
            ("window", "repack.cruftwindow", &self.window),
            ("window-memory", "repack.cruftwindowmemory", &self.window_memory),
            ("depth", "repack.cruftdepth", &self.depth),
            ("threads", "repack.cruftthreads", &self.threads),
        ] {
            if let Some(v) = pick(key, given) {
                args.push(format!("--{opt}={v}"));
            }
        }
        if self.quiet {
            args.push("-q".into());
        }
        args.push(base.display().to_string());
        args.push("--cruft".into());
        if let Some(e) = expiration {
            args.push(format!("--cruft-expiration={e}"));
        }
        args.push("--non-empty".into());
        let mut input = String::new();
        for p in packs {
            if replaced.contains(&p.file_name.as_str()) {
                input.push('-');
            }
            input.push_str(&p.file_name);
            input.push('\n');
        }
        crate::housekeeping::run_pack_objects(self.ctx, self.setup, &args, &input)
    }
}
