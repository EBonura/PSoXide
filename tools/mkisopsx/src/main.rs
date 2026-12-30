// SPDX-License-Identifier: GPL-2.0-or-later
//! `mkisopsx` -- wrap a PSX-EXE into a bootable PS1 disc image.
//!
//! Usage:
//!
//! ```text
//!   mkisopsx --exe path/to/hello-tri.exe --out hello.bin [--volume HELLO] [--iso]
//! ```
//!
//! Default output is a raw 2352-byte-per-sector `.bin` image -- the
//! format PSoXide's own CDROM loader expects and that most desktop
//! emulators (PCSX-Redux, Duckstation, Mednafen) also accept. Pass
//! `--iso` to emit a cooked 2048-byte-per-sector `.iso` instead
//! (smaller, accepted by a few tools that dislike raw sectors).
//!
//! Both flavours contain the same ISO 9660 filesystem: `SYSTEM.CNF`
//! (points the BIOS at `PSX.EXE`) and the EXE itself, both in the
//! root directory. Pass `--cdtest-sectors N` to insert deterministic
//! `CDTEST.BIN` stream-benchmark data in the fixed boot-area padding. Pass one or
//! more `--cdda-track <raw-pcm>` paths, or a newline-delimited
//! `--cdda-track-list <file>`, to append sector-aligned raw CD-DA
//! tracks into the same `.bin` and emit a sibling `.cue`.
//!
//! The tool is deliberately a tiny CLI -- actual encoding lives in
//! `psx-iso::iso9660` so it's reusable from build scripts, test
//! harnesses, or a future GUI bundler.

use psx_iso::scenes::{add_scene_disc_files_with, ScenePlan};
use psx_iso::{add_playtest_files, build_world_pack, Exe, IsoBuilder};
use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::{env, fs};

mod scenes;

const CDDA_PREGAP_SECTORS: u32 = 150;

struct Args {
    exe: PathBuf,
    out: PathBuf,
    volume: String,
    cooked_iso: bool,
    cdtest_sectors: Option<usize>,
    world_pack_rooms_dir: Option<PathBuf>,
    world_pack_extra_dirs: Vec<PathBuf>,
    world_pack_compress_rooms: bool,
    world_pack_order_file: Option<PathBuf>,
    ui_pack_dir: Option<PathBuf>,
    ui_pack_order_file: Option<PathBuf>,
    cdda_tracks: Vec<PathBuf>,
    system_area: Option<PathBuf>,
    files: Vec<PathBuf>,
    xa_files: Vec<PathBuf>,
    diag: bool,
    gate_file: Option<PathBuf>,
    scenes: Option<PathBuf>,
    core_image: Option<PathBuf>,
}

fn parse_args() -> Result<Args, String> {
    let mut exe: Option<PathBuf> = None;
    let mut out: Option<PathBuf> = None;
    let mut volume = String::from("PSOXIDE");
    let mut cooked_iso = false;
    let mut cdtest_sectors = None;
    let mut world_pack_rooms_dir = None;
    let mut world_pack_extra_dirs = Vec::new();
    let mut world_pack_compress_rooms = false;
    let mut world_pack_order_file = None;
    let mut ui_pack_dir = None;
    let mut ui_pack_order_file = None;
    let mut files = Vec::new();
    let mut xa_files = Vec::new();
    let mut cdda_tracks = Vec::new();
    let mut diag = false;
    let mut gate_file = None;
    let mut scenes = None;
    let mut core_image = None;
    let mut system_area = env::var_os("PSOXIDE_SYSTEM_AREA").map(PathBuf::from);
    let mut it = env::args().skip(1);
    while let Some(arg) = it.next() {
        match arg.as_str() {
            "--exe" | "-e" => {
                exe = Some(PathBuf::from(
                    it.next().ok_or_else(|| "--exe takes a path".to_string())?,
                ));
            }
            "--out" | "-o" => {
                out = Some(PathBuf::from(
                    it.next().ok_or_else(|| "--out takes a path".to_string())?,
                ));
            }
            "--volume" | "-v" => {
                volume = it
                    .next()
                    .ok_or_else(|| "--volume takes a string".to_string())?;
            }
            "--iso" => {
                cooked_iso = true;
            }
            "--diag" => {
                diag = true;
            }
            "--gate-file" => {
                gate_file = Some(PathBuf::from(
                    it.next()
                        .ok_or_else(|| "--gate-file needs a path".to_string())?,
                ));
            }
            "--cdtest-sectors" => {
                let raw = it
                    .next()
                    .ok_or_else(|| "--cdtest-sectors takes a sector count".to_string())?;
                let sectors = raw
                    .parse::<usize>()
                    .map_err(|_| format!("invalid --cdtest-sectors value: {raw}"))?;
                if sectors == 0 {
                    return Err("--cdtest-sectors must be greater than zero".to_string());
                }
                cdtest_sectors = Some(sectors);
            }
            "--world-pack-compress-rooms" => {
                world_pack_compress_rooms = true;
            }
            "--world-pack-rooms-dir" => {
                world_pack_rooms_dir =
                    Some(PathBuf::from(it.next().ok_or_else(|| {
                        "--world-pack-rooms-dir takes a path".to_string()
                    })?));
            }
            "--world-pack-extra-dir" => {
                world_pack_extra_dirs
                    .push(PathBuf::from(it.next().ok_or_else(|| {
                        "--world-pack-extra-dir takes a path".to_string()
                    })?));
            }
            "--world-pack-order-file" => {
                world_pack_order_file =
                    Some(PathBuf::from(it.next().ok_or_else(|| {
                        "--world-pack-order-file takes a path".to_string()
                    })?));
            }
            "--ui-pack-dir" => {
                ui_pack_dir = Some(PathBuf::from(
                    it.next()
                        .ok_or_else(|| "--ui-pack-dir takes a path".to_string())?,
                ));
            }
            "--ui-pack-order-file" => {
                ui_pack_order_file =
                    Some(PathBuf::from(it.next().ok_or_else(|| {
                        "--ui-pack-order-file takes a path".to_string()
                    })?));
            }
            "--cdda-track" => {
                cdda_tracks.push(PathBuf::from(
                    it.next()
                        .ok_or_else(|| "--cdda-track takes a path".to_string())?,
                ));
            }
            "--cdda-track-list" => {
                let path = PathBuf::from(
                    it.next()
                        .ok_or_else(|| "--cdda-track-list takes a path".to_string())?,
                );
                cdda_tracks.extend(read_cdda_track_list(&path)?);
            }
            "--system-area" => {
                system_area = Some(PathBuf::from(
                    it.next()
                        .ok_or_else(|| "--system-area takes a path".to_string())?,
                ));
            }
            "--file" => {
                files.push(PathBuf::from(
                    it.next().ok_or_else(|| "--file takes a path".to_string())?,
                ));
            }
            "--xa-file" => {
                xa_files.push(PathBuf::from(
                    it.next()
                        .ok_or_else(|| "--xa-file takes a path".to_string())?,
                ));
            }
            "--scenes" => {
                scenes = Some(PathBuf::from(
                    it.next()
                        .ok_or_else(|| "--scenes takes a path".to_string())?,
                ));
            }
            "--core-image" => {
                core_image = Some(PathBuf::from(
                    it.next()
                        .ok_or_else(|| "--core-image takes a path".to_string())?,
                ));
            }
            "--help" | "-h" => {
                return Err(String::from("help"));
            }
            other => return Err(format!("unknown argument: {other}")),
        }
    }
    let exe = exe.ok_or_else(|| "missing --exe".to_string())?;
    let out = out.ok_or_else(|| "missing --out".to_string())?;
    Ok(Args {
        exe,
        out,
        volume,
        cooked_iso,
        cdtest_sectors,
        world_pack_rooms_dir,
        world_pack_extra_dirs,
        world_pack_compress_rooms,
        world_pack_order_file,
        ui_pack_dir,
        ui_pack_order_file,
        cdda_tracks,
        system_area,
        files,
        xa_files,
        diag,
        gate_file,
        scenes,
        core_image,
    })
}

fn press_check(args: &Args, exe: &[u8]) -> Result<String, String> {
    let profile = psx_gate::profile::Profile::read(
        &Path::new(env!("CARGO_MANIFEST_DIR")).join("../../sdk/profile.toml"),
    )?;
    let own = match &args.gate_file {
        Some(file) => {
            let text = std::fs::read_to_string(file)
                .map_err(|e| format!("cannot read {}: {e}", file.display()))?;
            Some(psx_gate::profile::Profile::parse_program_file(&text, file)?)
        }
        None => None,
    };
    let label = args
        .exe
        .file_stem()
        .and_then(|stem| stem.to_str())
        .unwrap_or("");
    let verdict = psx_gate::press::check(exe, label, args.diag, &profile, own.as_ref())?;
    Ok(match verdict {
        psx_gate::press::Verdict::Receipt(program) => format!("psx-gate: receipt ok ({program})"),
        psx_gate::press::Verdict::Diag(program) => format!("psx-gate: diag receipt ok with --diag ({program})"),
        psx_gate::press::Verdict::Listed(program) => format!(
            "psx-gate: {program} has no receipt (listed as no-receipt until its build moves onto `psoxide-pgo apply`)"
        ),
        _ => String::from("psx-gate: ok"),
    })
}

fn print_usage() {
    eprintln!(
        "usage: mkisopsx --exe <file.exe> --out <file.bin> [--volume <id>] [--iso]\n\
         \n\
         Wraps a PSX-EXE into a bootable PS1 disc image containing\n\
         `SYSTEM.CNF` and `PSX.EXE` in the ISO 9660 root directory.\n\
         \n\
         --exe, -e       Path to the PSX-EXE (e.g. `hello-tri.exe`).\n\
         --out, -o       Destination path for the image.\n\
         --volume, -v    Volume identifier (default: PSOXIDE).\n\
         --diag          Accept an executable built with a diagnostic feature\n\
                         (a development disc; the lineup recipes never pass it).\n\
         --gate-file F   The program's own psx-gate.toml (its no-receipt entry, if it\n\
                         has one); the recipe that builds the program passes it.\n\
         --cdtest-sectors N\n\
                         Add deterministic CDTEST.BIN benchmark data\n\
                         before WORLD.PAK in the fixed boot-area padding.\n\
         --world-pack-rooms-dir PATH\n\
                         Pack room_*.psxc stream chunks into WORLD.PAK after\n\
         --world-pack-compress-rooms\n\
                         LZ4-compress each room chunk payload (HLZC wrapper);\n\
                         the guest decompresses in place after the CD read.\n\
                         the fixed boot area.\n\
         --world-pack-extra-dir PATH\n\
                         Also pack chunk_<id>.* payloads into WORLD.PAK.\n\
                         May be repeated for typed game asset chunks.\n\
         --world-pack-order-file PATH\n\
                         Optional newline-delimited room id order for\n\
                         WORLD.PAK payload placement.\n\
         --ui-pack-dir PATH\n\
                         Pack ui_*.psxt streamed UI images into UI.PAK\n\
                         immediately after WORLD.PAK.\n\
         --ui-pack-order-file PATH\n\
                         Optional newline-delimited UI asset index order\n\
                         for UI.PAK payload placement.\n\
         --cdda-track PATH\n\
                         Append a sector-aligned raw CD-DA track to\n\
                         the output .bin and emit a sibling .cue. May\n\
                         be repeated.\n\
         --cdda-track-list PATH\n\
                         Append sector-aligned raw CD-DA tracks from a\n\
                         newline-delimited list. Blank lines and lines\n\
                         starting with # are ignored.\n\
         --system-area PATH\n\
                         Inject the first 16 sectors from a local PS1\n\
                         system-area file or disc image. May also be\n\
                         supplied by PSOXIDE_SYSTEM_AREA.\n\
         --file PATH     Add PATH to the root directory under its upper-cased\n\
                         file name, after the fixed layout. Plain 2048-byte\n\
                         data sectors (e.g. a video-only .STR). May be\n\
                         repeated.\n\
         --xa-file PATH  Like --file, for raw 2336-byte CD-XA sectors\n\
                         (`psx-audio-cook xa-encode` music, psxavenc\n\
                         -t str / -t xa output): each sector keeps its\n\
                         subheader, EDC (Form 2) or EDC/ECC (Form 1) is\n\
                         rebuilt at the final LBA. Raw .bin output only.\n\
                         The file's LBA and size are printed.\n\
         --scenes PATH   Write SCENES.TBL (version 2) at LBA 22 from a scene\n\
                         manifest, boot exe (image 0) at LBA 23, the other\n\
                         images (program exes, overlay blobs) right after it\n\
                         while they fit the boot area, the rest after the\n\
                         packs. Manifest lines:\n\
                           program NAME file|- [core-hash=H] [reserve=LO-HI]\n\
                                   [reaches=SCENE,...] [carries=OVL,...]\n\
                           overlay NAME file owner=PROG load=ADDR\n\
                                   [class=resident|swap|volatile]\n\
                                   [place=before-world|before:FILE] [tail=N]\n\
                           scene NAME IMAGE start|entry=ADDR [credit=N]\n\
                                 [show-credit] [block=N]\n\
                         Image 0 is `program PSX.EXE -` (the --exe); each\n\
                         program has one `start` scene. Prints every row and\n\
                         each program's compact table copy size. See\n\
                         tools/mkisopsx/src/scenes.rs. Without it the disc\n\
                         is unchanged.\n\
         --core-image PATH\n\
                         The prebuilt psx-core.bin: its word FNV is the\n\
                         programs' core hash; every program must end with it.\n\
         --iso           Emit a cooked 2048-byte-per-sector .iso\n\
                         instead of the default raw 2352-byte .bin.\n"
    );
}

fn main() -> ExitCode {
    let args = match parse_args() {
        Ok(a) => a,
        Err(msg) if msg == "help" => {
            print_usage();
            return ExitCode::SUCCESS;
        }
        Err(msg) => {
            eprintln!("{msg}");
            print_usage();
            return ExitCode::from(2);
        }
    };
    if args.cooked_iso && !args.cdda_tracks.is_empty() {
        eprintln!("--cdda-track requires raw .bin output; .iso cannot carry audio tracks");
        return ExitCode::from(2);
    }

    let exe_bytes = match fs::read(&args.exe) {
        Ok(b) => b,
        Err(e) => {
            eprintln!("read {}: {e}", args.exe.display());
            return ExitCode::from(1);
        }
    };

    // Validate the input actually is a PSX-EXE before we bake it into
    // an ISO -- silently packing a corrupt file would produce a disc
    // that just sits at the BIOS screen, which is annoying to debug.
    if let Err(e) = Exe::parse(&exe_bytes) {
        eprintln!("{}: not a valid PSX-EXE ({e:?})", args.exe.display());
        return ExitCode::from(1);
    }

    // The architecture gate's receipt (sdk/profile.toml, sdk/docs/GATE.md): the one place every
    // program becomes a disc. The program is named by the executable's file stem.
    match press_check(&args, &exe_bytes) {
        Ok(note) => eprintln!("{note}"),
        Err(refusal) => {
            eprintln!("{refusal}");
            return ExitCode::from(1);
        }
    }

    let mut builder = IsoBuilder::new().volume_id(&args.volume);
    if let Some(path) = args.system_area.as_deref() {
        let bytes = match read_system_area(path) {
            Ok(bytes) => bytes,
            Err(e) => {
                eprintln!("{e}");
                return ExitCode::from(1);
            }
        };
        builder = match builder.system_area(bytes) {
            Ok(builder) => builder,
            Err(_) => {
                eprintln!(
                    "{} did not decode to exactly 16 cooked sectors",
                    path.display()
                );
                return ExitCode::from(1);
            }
        };
    }
    // No system area is the normal, permanent configuration: the disc gets
    // PSoXide's own boot logo and no Sony data. Unlicensed discs boot in
    // emulators and on unlocked/ODE consoles, the supported target set.
    let world_pack =
        if args.world_pack_rooms_dir.is_some() || !args.world_pack_extra_dirs.is_empty() {
            match build_world_pack_from_inputs(
                args.world_pack_rooms_dir.as_deref(),
                &args.world_pack_extra_dirs,
                args.world_pack_order_file.as_deref(),
                args.world_pack_compress_rooms,
            ) {
                Ok(pack) => Some(pack),
                Err(e) => {
                    eprintln!("{e}");
                    return ExitCode::from(1);
                }
            }
        } else {
            None
        };
    let ui_pack = match args.ui_pack_dir.as_deref() {
        Some(dir) => match build_ui_pack_from_dir(dir, args.ui_pack_order_file.as_deref()) {
            Ok(pack) => Some(pack),
            Err(e) => {
                eprintln!("{e}");
                return ExitCode::from(1);
            }
        },
        None => None,
    };
    // Canonical playtest-disc layout (SYSTEM.CNF, PSX.EXE, fixed boot-area
    // padding, optional CDTEST.BIN, WORLD.PAK, UI.PAK), shared with the editor's
    // embedded Play via add_playtest_files so the on-disc order cannot drift
    // from the cooked *_PACK_START_LBA values.
    // With --scenes the same layout gains SCENES.TBL ahead of the boot exe
    // and the manifest's slots; without it nothing about the disc changes.
    // --file inputs, read first: a scene disc may place an image right before one of them.
    let mut extra_files: Vec<(String, Vec<u8>)> = Vec::with_capacity(args.files.len());
    for path in &args.files {
        let name = match path.file_name().and_then(|n| n.to_str()) {
            Some(n) => n.to_ascii_uppercase(),
            None => {
                eprintln!("--file {}: no usable file name", path.display());
                return ExitCode::from(2);
            }
        };
        match fs::read(path) {
            Ok(bytes) => extra_files.push((name, bytes)),
            Err(e) => {
                eprintln!("read {}: {e}", path.display());
                return ExitCode::from(1);
            }
        }
    }
    if let Some(manifest) = &args.scenes {
        let plan = match read_scene_plan(manifest, args.core_image.as_deref()) {
            Ok(plan) => plan,
            Err(e) => {
                eprintln!("{e}");
                return ExitCode::from(1);
            }
        };
        match add_scene_disc_files_with(
            &mut builder,
            exe_bytes,
            world_pack,
            ui_pack,
            args.cdtest_sectors,
            &plan,
            &extra_files,
        ) {
            Ok(pressed) => {
                println!(
                    "{}: LBA {}, boot scene {}",
                    psx_iso::scenes::abi::TABLE_FILE_NAME,
                    psx_iso::scenes::abi::TABLE_LBA,
                    pressed.boot_scene
                );
                for (index, image) in pressed.images.iter().enumerate() {
                    println!(
                        "image {index} {:?} {}: LBA {}, size {}, load {:#010x}, fnv {:#010x}, core {:#010x}, evicts {:#010x}, owner {}",
                        image.kind,
                        image.class.map_or("-", |c| match c {
                            psx_iso::scenes::abi::Class::ResidentSet => "resident",
                            psx_iso::scenes::abi::Class::Swap => "swap",
                            psx_iso::scenes::abi::Class::Volatile => "volatile",
                        }),
                        image.lba,
                        image.size,
                        image.load_addr,
                        image.checksum,
                        image.core_hash,
                        image.evicts,
                        image.owner
                    );
                }
                for scene in &pressed.scenes {
                    println!(
                        "scene {} {}: image {}, entry {:#010x}, flags {:#04x}, credit {}",
                        scene.id,
                        scene.name_str(),
                        scene.image,
                        scene.entry,
                        scene.flags,
                        scene.partner_credit
                    );
                }
                for copy in &pressed.compact {
                    println!(
                        "image {} compact table: {} bytes ({} scenes, images {:#010x})",
                        copy.image,
                        copy.bytes.len(),
                        copy.scenes.len(),
                        copy.images
                    );
                }
            }
            Err(error) => {
                eprintln!("scene disc layout error: {error:?}");
                return ExitCode::from(1);
            }
        }
    } else if args.core_image.is_some() {
        eprintln!("--core-image needs --scenes");
        return ExitCode::from(2);
    } else if let Err(error) = add_playtest_files(
        &mut builder,
        exe_bytes,
        world_pack,
        ui_pack,
        args.cdtest_sectors,
    ) {
        eprintln!("playtest disc layout error: {error:?}");
        return ExitCode::from(1);
    }

    // A scene disc placed them already.
    if args.scenes.is_none() {
        for (name, bytes) in extra_files {
            builder.add_file(&name, bytes);
        }
    }

    if args.cooked_iso && !args.xa_files.is_empty() {
        eprintln!("--xa-file requires raw .bin output");
        return ExitCode::from(2);
    }
    for path in &args.xa_files {
        let name = match path.file_name().and_then(|n| n.to_str()) {
            Some(n) => n.to_ascii_uppercase(),
            None => {
                eprintln!("--xa-file {}: no usable file name", path.display());
                return ExitCode::from(2);
            }
        };
        let bytes = match fs::read(path) {
            Ok(bytes) => bytes,
            Err(e) => {
                eprintln!("read {}: {e}", path.display());
                return ExitCode::from(1);
            }
        };
        if builder.add_xa_file(&name, bytes).is_none() {
            eprintln!(
                "--xa-file {}: size is not a multiple of {} bytes",
                path.display(),
                psx_iso::XA_SECTOR_SIZE
            );
            return ExitCode::from(1);
        }
    }

    let extents = builder.file_extents();
    // The packs must land where the executable's cooked manifest says (the manifest sits beside the
    // world-pack order file in the generated directory).
    if let Some(order) = &args.world_pack_order_file {
        let manifest = order.with_file_name("level_manifest.cooked.rs");
        if let Ok(text) = std::fs::read_to_string(&manifest) {
            if let Err(error) = psx_iso::verify_playtest_layout(&text, &extents) {
                eprintln!("{}: {error}", manifest.display());
                return ExitCode::from(1);
            }
        }
    }
    for path in args.files.iter().chain(&args.xa_files) {
        let name = path
            .file_name()
            .and_then(|n| n.to_str())
            .map(str::to_ascii_uppercase)
            .unwrap_or_default();
        if let Some((_, lba, sectors)) = extents.iter().find(|(n, _, _)| *n == name) {
            println!("{name}: LBA {lba}, {sectors} sectors");
        }
    }

    let (mut image, sector_size, format_label) = if args.cooked_iso {
        let iso = builder.build();
        (iso, psx_iso::iso9660::SECTOR_SIZE, "cooked .iso")
    } else {
        let bin = builder.build_bin();
        (bin, psx_iso::iso9660::RAW_SECTOR_SIZE, "raw .bin")
    };

    let cdda_tracks = if args.cdda_tracks.is_empty() {
        Vec::new()
    } else {
        match append_cdda_tracks_to_image(&mut image, &args.cdda_tracks) {
            Ok(tracks) => tracks,
            Err(e) => {
                eprintln!("{e}");
                return ExitCode::from(1);
            }
        }
    };

    if let Err(e) = fs::write(&args.out, &image) {
        eprintln!("write {}: {e}", args.out.display());
        return ExitCode::from(1);
    }

    if !args.cooked_iso {
        let cue_path = args.out.with_extension("cue");
        if let Err(e) = write_cue(&cue_path, &args.out, &cdda_tracks) {
            eprintln!("{e}");
            return ExitCode::from(1);
        }
        println!("wrote {}", cue_path.display());
    }

    println!(
        "wrote {} ({} bytes = {} sectors, {format_label}) from {}",
        args.out.display(),
        image.len(),
        image.len() / sector_size,
        args.exe.display(),
    );
    ExitCode::SUCCESS
}

fn read_scene_plan(manifest: &Path, core_image: Option<&Path>) -> Result<ScenePlan, String> {
    let text =
        fs::read_to_string(manifest).map_err(|e| format!("read {}: {e}", manifest.display()))?;
    let base = manifest.parent().unwrap_or_else(|| Path::new(""));
    let mut plan = scenes::parse_manifest(&text, base, &mut |path| {
        fs::read(path).map_err(|e| format!("read {}: {e}", path.display()))
    })?;
    plan.core_image = match core_image {
        Some(path) => Some(fs::read(path).map_err(|e| format!("read {}: {e}", path.display()))?),
        None => None,
    };
    Ok(plan)
}

fn read_cdda_track_list(path: &Path) -> Result<Vec<PathBuf>, String> {
    let text = fs::read_to_string(path).map_err(|e| format!("read {}: {e}", path.display()))?;
    let base = path.parent().unwrap_or_else(|| Path::new(""));
    let mut tracks = Vec::new();
    for (line_index, line) in text.lines().enumerate() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        let track = PathBuf::from(trimmed);
        tracks.push(if track.is_absolute() {
            track
        } else {
            base.join(track)
        });
        if tracks.len() > 98 {
            return Err(format!(
                "{}:{} exceeds the 98 CD-DA track limit",
                path.display(),
                line_index + 1
            ));
        }
    }
    Ok(tracks)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct CddaCueTrack {
    number: u8,
    index0_sector: u32,
    index1_sector: u32,
}

fn append_cdda_tracks_to_image(
    image: &mut Vec<u8>,
    tracks: &[PathBuf],
) -> Result<Vec<CddaCueTrack>, String> {
    let mut cue_tracks = Vec::with_capacity(tracks.len());
    for (index, track) in tracks.iter().enumerate() {
        if index >= 98 {
            return Err("CUE sheets can only address tracks 01 through 99".to_string());
        }
        let bytes = fs::read(track).map_err(|e| format!("read {}: {e}", track.display()))?;
        if bytes.is_empty() || bytes.len() % psx_iso::SECTOR_BYTES != 0 {
            return Err(format!(
                "{} is not a non-empty whole number of 2352-byte CDDA sectors",
                track.display()
            ));
        }
        let index0_sector = (image.len() / psx_iso::SECTOR_BYTES) as u32;
        image.resize(
            image.len() + CDDA_PREGAP_SECTORS as usize * psx_iso::SECTOR_BYTES,
            0,
        );
        let index1_sector = (image.len() / psx_iso::SECTOR_BYTES) as u32;
        image.extend_from_slice(&bytes);
        cue_tracks.push(CddaCueTrack {
            number: (index + 2) as u8,
            index0_sector,
            index1_sector,
        });
    }
    Ok(cue_tracks)
}

fn write_cue(
    cue_path: &Path,
    image_path: &Path,
    cdda_tracks: &[CddaCueTrack],
) -> Result<(), String> {
    let data_name = cue_file_name(image_path)?;
    let mut text = String::new();
    text.push_str(&format!(
        "FILE \"{}\" BINARY\n  TRACK 01 MODE2/2352\n    INDEX 01 00:00:00\n",
        data_name
    ));
    for track in cdda_tracks {
        text.push_str(&format!(
            "  TRACK {:02} AUDIO\n    INDEX 00 {}\n    INDEX 01 {}\n",
            track.number,
            cue_msf(track.index0_sector),
            cue_msf(track.index1_sector)
        ));
    }
    fs::write(cue_path, text).map_err(|e| format!("write {}: {e}", cue_path.display()))
}

fn cue_msf(frames: u32) -> String {
    let m = frames / (60 * 75);
    let s = (frames / 75) % 60;
    let f = frames % 75;
    format!("{m:02}:{s:02}:{f:02}")
}

fn cue_file_name(path: &Path) -> Result<String, String> {
    let name = path
        .file_name()
        .and_then(|name| name.to_str())
        .ok_or_else(|| format!("{} has no UTF-8 file name", path.display()))?;
    if name.contains('"') || name.contains('\n') || name.contains('\r') {
        return Err(format!(
            "{} is not safe for a CUE FILE line",
            path.display()
        ));
    }
    Ok(name.to_string())
}

fn read_system_area(path: &Path) -> Result<Vec<u8>, String> {
    let bytes = fs::read(path).map_err(|e| format!("read {}: {e}", path.display()))?;
    extract_system_area(&bytes).map_err(|e| format!("{}: {e}", path.display()))
}

fn extract_system_area(bytes: &[u8]) -> Result<Vec<u8>, String> {
    const COOKED_BYTES: usize = 16 * psx_iso::iso9660::SECTOR_SIZE;
    const RAW_BYTES: usize = 16 * psx_iso::iso9660::RAW_SECTOR_SIZE;

    if bytes.len() >= RAW_BYTES && looks_like_raw_sector(&bytes[..psx_iso::SECTOR_BYTES]) {
        let mut out = Vec::with_capacity(COOKED_BYTES);
        for sector in bytes[..RAW_BYTES].chunks_exact(psx_iso::SECTOR_BYTES) {
            out.extend_from_slice(&sector[24..24 + psx_iso::iso9660::SECTOR_SIZE]);
        }
        return Ok(out);
    }

    if bytes.len() >= COOKED_BYTES {
        return Ok(bytes[..COOKED_BYTES].to_vec());
    }

    Err(format!(
        "system area needs at least {COOKED_BYTES} cooked bytes or {RAW_BYTES} raw bytes"
    ))
}

fn looks_like_raw_sector(sector: &[u8]) -> bool {
    sector.len() >= psx_iso::SECTOR_BYTES
        && sector[0] == 0x00
        && sector[11] == 0x00
        && sector[1..11] == [0xff; 10]
}

fn build_world_pack_from_inputs(
    rooms_dir: Option<&std::path::Path>,
    extra_dirs: &[PathBuf],
    order_file: Option<&std::path::Path>,
    compress_rooms: bool,
) -> Result<Vec<u8>, String> {
    let mut chunks = Vec::new();
    if let Some(dir) = rooms_dir {
        append_world_pack_room_chunks(&mut chunks, dir, compress_rooms)?;
    }
    for dir in extra_dirs {
        append_world_pack_extra_chunks(&mut chunks, dir, compress_rooms)?;
    }
    chunks.sort_by_key(|(chunk_id, _)| *chunk_id);
    reject_duplicate_chunk_ids(&chunks)?;
    if let Some(order_file) = order_file {
        let order = read_world_pack_order_file(order_file)?;
        if chunks.is_empty() && order.is_empty() {
            return Ok(build_world_pack(&[]));
        }
        apply_world_pack_order(&mut chunks, &order, order_file)?;
    }
    if chunks.is_empty() {
        return Err("no WORLD.PAK chunks found".to_string());
    }
    let refs: Vec<(u32, &[u8])> = chunks
        .iter()
        .map(|(chunk_id, bytes)| (*chunk_id, bytes.as_slice()))
        .collect();
    Ok(build_world_pack(&refs))
}

fn append_world_pack_room_chunks(
    chunks: &mut Vec<(u32, Vec<u8>)>,
    dir: &std::path::Path,
    compress: bool,
) -> Result<(), String> {
    let entries = fs::read_dir(dir).map_err(|e| format!("read {}: {e}", dir.display()))?;
    for entry in entries {
        let entry = entry.map_err(|e| format!("read {}: {e}", dir.display()))?;
        let path = entry.path();
        if !is_world_pack_room_payload(&path) {
            continue;
        }
        let Some(stem) = path.file_stem().and_then(|stem| stem.to_str()) else {
            continue;
        };
        let Some(raw_index) = stem.strip_prefix("room_") else {
            continue;
        };
        let chunk_id = raw_index
            .parse::<u32>()
            .map_err(|_| format!("invalid room chunk filename: {}", path.display()))?;
        let bytes = fs::read(&path).map_err(|e| format!("read {}: {e}", path.display()))?;
        let bytes = if compress {
            compress_room_chunk(bytes)
        } else {
            bytes
        };
        chunks.push((chunk_id, bytes));
    }
    Ok(())
}

/// LZ4-wrap one room payload: `HLZC | u32 raw_len | lz4 block`. The guest
/// reads the (smaller) chunk to the head of its map buffer, moves the payload
/// to the buffer tail, and decompresses tail -> head in place. Keeps the raw
/// bytes when compression doesn't help (guest passes non-HLZC through).
fn compress_room_chunk(raw: Vec<u8>) -> Vec<u8> {
    let comp = lz4_flex::block::compress(&raw);
    if comp.len() + 8 >= raw.len() {
        return raw;
    }
    let mut out = Vec::with_capacity(comp.len() + 8);
    out.extend_from_slice(b"HLZC");
    out.extend_from_slice(&(raw.len() as u32).to_le_bytes());
    out.extend_from_slice(&comp);
    out
}

fn append_world_pack_extra_chunks(
    chunks: &mut Vec<(u32, Vec<u8>)>,
    dir: &std::path::Path,
    compress: bool,
) -> Result<(), String> {
    let entries = fs::read_dir(dir).map_err(|e| format!("read {}: {e}", dir.display()))?;
    for entry in entries {
        let entry = entry.map_err(|e| format!("read {}: {e}", dir.display()))?;
        let path = entry.path();
        if !path.is_file() {
            continue;
        }
        let Some(stem) = path.file_stem().and_then(|stem| stem.to_str()) else {
            continue;
        };
        let Some(raw_index) = stem.strip_prefix("chunk_") else {
            continue;
        };
        let chunk_id = raw_index
            .parse::<u32>()
            .map_err(|_| format!("invalid WORLD.PAK chunk filename: {}", path.display()))?;
        let bytes = fs::read(&path).map_err(|e| format!("read {}: {e}", path.display()))?;
        let bytes = if compress && chunk_id >= 3000 {
            compress_room_chunk(bytes)
        } else {
            bytes
        };
        chunks.push((chunk_id, bytes));
    }
    Ok(())
}

fn reject_duplicate_chunk_ids(chunks: &[(u32, Vec<u8>)]) -> Result<(), String> {
    let mut seen = HashSet::new();
    for (chunk_id, _) in chunks {
        if !seen.insert(*chunk_id) {
            return Err(format!("duplicate WORLD.PAK chunk id {chunk_id}"));
        }
    }
    Ok(())
}

fn build_ui_pack_from_dir(
    dir: &std::path::Path,
    order_file: Option<&std::path::Path>,
) -> Result<Vec<u8>, String> {
    let mut chunks = Vec::new();
    let entries = fs::read_dir(dir).map_err(|e| format!("read {}: {e}", dir.display()))?;
    for entry in entries {
        let entry = entry.map_err(|e| format!("read {}: {e}", dir.display()))?;
        let path = entry.path();
        if path.extension().and_then(|ext| ext.to_str()) != Some("psxt") {
            continue;
        }
        let Some(stem) = path.file_stem().and_then(|stem| stem.to_str()) else {
            continue;
        };
        let Some(raw_index) = stem.strip_prefix("ui_") else {
            continue;
        };
        let chunk_id = raw_index
            .parse::<u32>()
            .map_err(|_| format!("invalid UI chunk filename: {}", path.display()))?;
        let bytes = fs::read(&path).map_err(|e| format!("read {}: {e}", path.display()))?;
        chunks.push((chunk_id, bytes));
    }
    chunks.sort_by_key(|(chunk_id, _)| *chunk_id);
    if chunks.is_empty() {
        return Err(format!("no ui_*.psxt files found in {}", dir.display()));
    }
    if let Some(order_file) = order_file {
        let order = read_world_pack_order_file(order_file)?;
        apply_world_pack_order(&mut chunks, &order, order_file)?;
    }
    let refs: Vec<(u32, &[u8])> = chunks
        .iter()
        .map(|(chunk_id, bytes)| (*chunk_id, bytes.as_slice()))
        .collect();
    Ok(build_world_pack(&refs))
}

fn read_world_pack_order_file(path: &std::path::Path) -> Result<Vec<u32>, String> {
    let text = fs::read_to_string(path).map_err(|e| format!("read {}: {e}", path.display()))?;
    parse_world_pack_order(&text).map_err(|e| format!("{}: {e}", path.display()))
}

fn parse_world_pack_order(text: &str) -> Result<Vec<u32>, String> {
    let mut order = Vec::new();
    let mut seen = HashSet::new();
    for (line_index, line) in text.lines().enumerate() {
        let trimmed = line.split('#').next().unwrap_or("").trim();
        if trimmed.is_empty() {
            continue;
        }
        let room = trimmed
            .parse::<u32>()
            .map_err(|_| format!("line {} is not a room id: {trimmed}", line_index + 1))?;
        if !seen.insert(room) {
            return Err(format!(
                "duplicate room id {room} on line {}",
                line_index + 1
            ));
        }
        order.push(room);
    }
    Ok(order)
}

fn apply_world_pack_order(
    rooms: &mut Vec<(u32, Vec<u8>)>,
    order: &[u32],
    order_file: &std::path::Path,
) -> Result<(), String> {
    if order.is_empty() {
        return Err(format!(
            "{}: world pack order is empty",
            order_file.display()
        ));
    }
    let mut ordered = Vec::with_capacity(rooms.len());
    for &chunk_id in order {
        let Some(index) = rooms.iter().position(|(room, _)| *room == chunk_id) else {
            return Err(format!(
                "{}: room id {chunk_id} has no matching room_{chunk_id:03}.psxc/.psxw",
                order_file.display()
            ));
        };
        ordered.push(rooms.remove(index));
    }
    if !rooms.is_empty() {
        let missing = rooms
            .iter()
            .map(|(chunk_id, _)| chunk_id.to_string())
            .collect::<Vec<_>>()
            .join(", ");
        return Err(format!(
            "{}: order file missing room ids {missing}",
            order_file.display()
        ));
    }
    *rooms = ordered;
    Ok(())
}

fn is_world_pack_room_payload(path: &std::path::Path) -> bool {
    matches!(
        path.extension().and_then(|ext| ext.to_str()),
        Some("psxc" | "psxw")
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn world_pack_order_parser_allows_comments_and_blank_lines() {
        assert_eq!(
            parse_world_pack_order(" 2\n# comment\n0 # spawn neighbour\n\n3\n").unwrap(),
            vec![2, 0, 3]
        );
    }

    #[test]
    fn world_pack_order_rejects_duplicates() {
        let err = parse_world_pack_order("1\n1\n").unwrap_err();
        assert!(err.contains("duplicate room id 1"));
    }

    #[test]
    fn world_pack_order_reorders_room_payloads() {
        let mut rooms = vec![(0, vec![0]), (1, vec![1]), (2, vec![2])];
        apply_world_pack_order(
            &mut rooms,
            &[2, 0, 1],
            std::path::Path::new("world_pack_order.txt"),
        )
        .unwrap();

        assert_eq!(
            rooms.iter().map(|(room, _)| *room).collect::<Vec<_>>(),
            vec![2, 0, 1]
        );
    }

    #[test]
    fn world_pack_extra_dir_packs_chunk_prefixed_payloads() {
        let dir = std::env::temp_dir().join(format!(
            "mkisopsx-test-{}-{}",
            std::process::id(),
            "extra-world-pack"
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("chunk_1000.psxm"), [0xa5, 0x5a]).unwrap();
        std::fs::write(dir.join("ignored.psxm"), [0]).unwrap();

        let pack =
            build_world_pack_from_inputs(None, std::slice::from_ref(&dir), None, false).unwrap();
        assert_eq!(&pack[..8], b"PSOXWPAK");
        assert_eq!(u32::from_le_bytes(pack[12..16].try_into().unwrap()), 1);
        assert_eq!(u32::from_le_bytes(pack[28..32].try_into().unwrap()), 1000);

        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn explicit_empty_order_builds_a_header_only_world_pack() {
        let dir = std::env::temp_dir().join(format!(
            "mkisopsx-test-{}-{}",
            std::process::id(),
            "empty-world-pack"
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let order = dir.join("world_pack_order.txt");
        std::fs::write(&order, "# resident PXBSP has no PSXW chunks\n").unwrap();

        let pack = build_world_pack_from_inputs(Some(&dir), &[], Some(&order), false).unwrap();
        assert_eq!(&pack[..8], b"PSOXWPAK");
        assert_eq!(u32::from_le_bytes(pack[12..16].try_into().unwrap()), 0);

        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn cue_file_name_rejects_unsafe_names() {
        assert_eq!(
            cue_file_name(std::path::Path::new("song.bin")).unwrap(),
            "song.bin"
        );
        assert!(cue_file_name(std::path::Path::new("bad\"name.bin")).is_err());
    }

    #[test]
    fn cue_msf_formats_file_relative_frames() {
        assert_eq!(cue_msf(0), "00:00:00");
        assert_eq!(cue_msf(74), "00:00:74");
        assert_eq!(cue_msf(75), "00:01:00");
        assert_eq!(cue_msf(150), "00:02:00");
    }

    #[test]
    fn extract_system_area_accepts_cooked_bytes() {
        let mut bytes = vec![0u8; 16 * psx_iso::iso9660::SECTOR_SIZE + 1];
        bytes[4 * psx_iso::iso9660::SECTOR_SIZE] = 0xa5;
        let area = extract_system_area(&bytes).unwrap();
        assert_eq!(area.len(), 16 * psx_iso::iso9660::SECTOR_SIZE);
        assert_eq!(area[4 * psx_iso::iso9660::SECTOR_SIZE], 0xa5);
    }

    #[test]
    fn extract_system_area_accepts_raw_bytes() {
        let mut bytes = vec![0u8; 16 * psx_iso::SECTOR_BYTES];
        for lba in 0..16 {
            let sector = &mut bytes[lba * psx_iso::SECTOR_BYTES..(lba + 1) * psx_iso::SECTOR_BYTES];
            sector[0] = 0;
            sector[1..11].fill(0xff);
            sector[11] = 0;
        }
        bytes[4 * psx_iso::SECTOR_BYTES + 24] = 0x5a;
        let area = extract_system_area(&bytes).unwrap();
        assert_eq!(area.len(), 16 * psx_iso::iso9660::SECTOR_SIZE);
        assert_eq!(area[4 * psx_iso::iso9660::SECTOR_SIZE], 0x5a);
    }

    #[test]
    fn cdda_tracks_are_appended_to_single_bin_with_index_offsets() {
        let dir = std::env::temp_dir().join(format!(
            "mkisopsx-test-{}-{}",
            std::process::id(),
            "single-bin-cdda"
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        let track_path = dir.join("track02.cdda");
        let mut audio = vec![0x7au8; psx_iso::SECTOR_BYTES * 2];
        audio[psx_iso::SECTOR_BYTES] = 0x5d;
        std::fs::write(&track_path, &audio).unwrap();

        let mut image = vec![0x11u8; psx_iso::SECTOR_BYTES * 10];
        let tracks = append_cdda_tracks_to_image(&mut image, &[track_path]).unwrap();
        assert_eq!(
            tracks,
            vec![CddaCueTrack {
                number: 2,
                index0_sector: 10,
                index1_sector: 160,
            }]
        );
        assert_eq!(image.len(), psx_iso::SECTOR_BYTES * 162);
        assert_eq!(image[10 * psx_iso::SECTOR_BYTES], 0);
        assert_eq!(image[160 * psx_iso::SECTOR_BYTES], 0x7a);
        assert_eq!(image[161 * psx_iso::SECTOR_BYTES], 0x5d);

        let cue_path = dir.join("game.cue");
        let image_path = dir.join("game.bin");
        write_cue(&cue_path, &image_path, &tracks).unwrap();
        let cue = std::fs::read_to_string(cue_path).unwrap();
        assert!(cue.contains("FILE \"game.bin\" BINARY\n"));
        assert!(cue.contains("  TRACK 02 AUDIO\n"));
        assert!(cue.contains("    INDEX 00 00:00:10\n"));
        assert!(cue.contains("    INDEX 01 00:02:10\n"));

        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn cdda_track_list_skips_comments_and_resolves_relative_paths() {
        let dir = std::env::temp_dir().join(format!(
            "mkisopsx-test-{}-{}",
            std::process::id(),
            "cdda-list"
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        let list_path = dir.join("tracks.txt");
        let absolute = dir.join("absolute track.cdda");
        std::fs::write(
            &list_path,
            format!(
                "# generated tracks\n\ntrack 02.cdda\n{}\n",
                absolute.display()
            ),
        )
        .unwrap();

        let tracks = read_cdda_track_list(&list_path).unwrap();
        assert_eq!(tracks, vec![dir.join("track 02.cdda"), absolute]);

        std::fs::remove_dir_all(dir).unwrap();
    }
}
