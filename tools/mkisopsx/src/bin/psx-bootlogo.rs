//! The console's boot screen logo: build PSoXide's own, or put one on a finished disc.
//!
//! - `psx-bootlogo make OUT.tmd` writes the PSoXide X (`crates/psx-iso/assets`).
//! - `psx-bootlogo apply [--blank-text] IN.bin OUT.bin [LOGO.tmd]` copies a raw disc image and gives
//!   the copy the boot screen (text line and logo): data, EDC and ECC of sectors 4 to 11. It then reads both
//!   files back and fails if any other byte differs. Without LOGO.tmd it is the PSoXide X.
//!   `--blank-text` leaves out the line "Built with PSoXide".

use psx_iso::boot_logo::{
    write_boot_screen, LogoModel, Triangle, BLANK_TEXT, BOOT_TEXT, LOGO_BYTES, LOGO_SECTOR,
    LOGO_SECTORS, PSOXIDE_LOGO, TEXT_BYTES, TEXT_SECTOR,
};
use psx_iso::iso9660::RAW_SECTOR_SIZE;
use std::fs::{self, File, OpenOptions};
use std::io::{BufReader, Read, Seek, SeekFrom, Write};
use std::path::Path;
use std::process::ExitCode;

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    let (text, args) = match &args[..] {
        ["apply", "--blank-text", rest @ ..] => (BLANK_TEXT, [&["apply"], rest].concat()),
        all => (BOOT_TEXT, all.to_vec()),
    };
    let result = match args[..] {
        ["make", out] => make(Path::new(out)),
        ["apply", input, out] => apply(
            Path::new(input),
            Path::new(out),
            text,
            PSOXIDE_LOGO.to_vec(),
        ),
        ["apply", input, out, logo] => fs::read(logo)
            .map_err(|e| format!("{logo}: {e}"))
            .and_then(|logo| apply(Path::new(input), Path::new(out), text, logo)),
        _ => {
            eprintln!(
                "usage: psx-bootlogo make OUT.tmd\n       \
                 psx-bootlogo apply [--blank-text] IN.bin OUT.bin [LOGO.tmd]"
            );
            return ExitCode::from(2);
        }
    };
    match result {
        Ok(note) => {
            println!("{note}");
            ExitCode::SUCCESS
        }
        Err(e) => {
            eprintln!("psx-bootlogo: {e}");
            ExitCode::FAILURE
        }
    }
}

fn make(out: &Path) -> Result<String, String> {
    let model = psoxide_x();
    let logo = model.encode().map_err(|e| e.to_string())?;
    fs::write(out, &logo).map_err(|e| format!("{}: {e}", out.display()))?;
    Ok(format!(
        "{}: {} triangles, {} of {LOGO_BYTES} bytes",
        out.display(),
        model.triangles.len(),
        logo.len()
    ))
}

fn apply(
    input: &Path,
    out: &Path,
    text: &[u8; TEXT_BYTES],
    logo: Vec<u8>,
) -> Result<String, String> {
    let file = |path: &Path, e: std::io::Error| format!("{}: {e}", path.display());
    if out.exists() {
        return Err(format!("{} exists, not overwriting it", out.display()));
    }
    let mut head = vec![0u8; (LOGO_SECTOR + LOGO_SECTORS) * RAW_SECTOR_SIZE];
    File::open(input)
        .and_then(|mut f| f.read_exact(&mut head))
        .map_err(|e| file(input, e))?;
    write_boot_screen(&mut head, text, &logo).map_err(|e| format!("{}: {e}", input.display()))?;

    fs::copy(input, out).map_err(|e| file(out, e))?;
    let start = TEXT_SECTOR * RAW_SECTOR_SIZE;
    // A read-only disc image makes a read-only copy.
    let mut permissions = fs::metadata(out).map_err(|e| file(out, e))?.permissions();
    let read_only = permissions.readonly();
    if read_only {
        #[allow(clippy::permissions_set_readonly_false)]
        permissions.set_readonly(false);
        fs::set_permissions(out, permissions.clone()).map_err(|e| file(out, e))?;
    }
    OpenOptions::new()
        .write(true)
        .open(out)
        .and_then(|mut f| {
            f.seek(SeekFrom::Start(start as u64))?;
            f.write_all(&head[start..])?;
            f.sync_all()
        })
        .map_err(|e| file(out, e))?;
    if read_only {
        permissions.set_readonly(true);
        fs::set_permissions(out, permissions).map_err(|e| file(out, e))?;
    }

    let changed = compare(input, out)?;
    Ok(format!(
        "{}: {changed} bytes changed, all in the data, EDC and ECC of sectors {TEXT_SECTOR} to {}; \
         every other byte equals {}",
        out.display(),
        LOGO_SECTOR + LOGO_SECTORS - 1,
        input.display()
    ))
}

/// Count the bytes that differ. An error if one lies outside the boot screen's sectors or in a
/// header.
fn compare(input: &Path, out: &Path) -> Result<usize, String> {
    let open = |path: &Path| {
        let file = File::open(path).map_err(|e| format!("{}: {e}", path.display()))?;
        let length = file.metadata().map_err(|e| e.to_string())?.len();
        Ok::<_, String>((BufReader::with_capacity(1 << 20, file), length))
    };
    let ((mut a, a_length), (mut b, b_length)) = (open(input)?, open(out)?);
    if a_length != b_length {
        return Err(format!("sizes differ: {a_length} and {b_length} bytes"));
    }
    let (mut left, mut right) = ([0u8; RAW_SECTOR_SIZE], [0u8; RAW_SECTOR_SIZE]);
    let (mut changed, mut done, mut lba) = (0, 0, 0);
    while done < a_length {
        let length = (a_length - done).min(RAW_SECTOR_SIZE as u64) as usize;
        a.read_exact(&mut left[..length])
            .and_then(|()| b.read_exact(&mut right[..length]))
            .map_err(|e| e.to_string())?;
        for at in (0..length).filter(|&at| left[at] != right[at]) {
            if !(TEXT_SECTOR..LOGO_SECTOR + LOGO_SECTORS).contains(&lba) || at < 24 {
                return Err(format!("byte {at} of sector {lba} changed, it must not"));
            }
            changed += 1;
        }
        done += length as u64;
        lba += 1;
    }
    Ok(changed)
}

// ---------- The mark ----------------------------------------------------

type Point = [f64; 2];
type Vector = [f64; 3];
type Matrix = [Vector; 3];

/// The X of the PSoXide logo, clockwise from its top left corner, in the logo's own units.
const OUTLINE: [Point; 12] = [
    [-37.5, -34.0],
    [-19.0, -34.0],
    [0.0, -9.0],
    [19.0, -34.0],
    [37.5, -34.0],
    [12.4, 0.0],
    [37.5, 34.0],
    [19.0, 34.0],
    [0.0, 9.0],
    [-19.0, 34.0],
    [-37.5, 34.0],
    [-12.4, 0.0],
];
/// Each arm: its two tips, then the corners they run to, clockwise.
const ARMS: [[usize; 4]; 4] = [[0, 1, 2, 11], [3, 4, 5, 2], [6, 7, 8, 5], [9, 10, 11, 8]];
/// Keeps the mark clear of the shell's own word below it and of a TV's overscan above.
const SCALE: f64 = 15.3;
const DEPTH: f64 = 17.0;
const BEVEL: f64 = 2.8;

/// (sine, cosine) of the shell's own turn, 260 and -30 of 4096.
const SHELL_PITCH: [f64; 2] = [0.388_345_046_698_826_3, 0.921_514_039_342_042];
const SHELL_YAW: [f64; 2] = [-0.046_003_182_130_914_62, 0.998_941_293_186_856_9];
/// (sine, cosine) of the turn the mark is seen at: 0.40 and -0.16 radians.
const YAW: [f64; 2] = [0.389_418_342_308_650_5, 0.921_060_994_002_885_1];
const PITCH: [f64; 2] = [-0.159_318_206_614_245_97, 0.987_227_283_375_627];
/// How far the mark moves from where the shell puts the model's origin.
const MOVE: Vector = [-30.0, -85.0, 0.0];

const CYAN: Vector = [0.0, 205.0, 245.0];
const GLINT: Vector = [200.0, 235.0, 255.0];
const LAMP: Vector = [255.0, 138.0, 40.0];
/// Towards the cool light (up, left, front) and the warm lamp (low, right).
const COOL_FROM: Vector = [-0.45, -0.8, -0.5];
const LAMP_FROM: Vector = [0.75, 0.6, -0.2];
/// Every face has this normal. The shell's light on it is 1.23, which makes up for what the last
/// step of its fade still takes, so faces show the colour they carry.
const LIT: [i16; 3] = [0, 0, 3629];

#[derive(Clone, Copy, PartialEq)]
enum Part {
    Front,
    Bevel,
    Side,
}

/// One flat colour per facet. Facets cut into colour steps looked worse on the real screen: the
/// console draws between whole pixels, so every cut puts a kink in the edge.
fn psoxide_x() -> LogoModel {
    let mut mark = Mark::default();
    let face = inset(BEVEL);
    let [front, edge, back] = [-DEPTH / 2.0, -DEPTH / 2.0 + BEVEL, DEPTH / 2.0];
    let at = |[x, y]: Point, z: f64| [x, y, z];

    mark.quad([2, 5, 8, 11].map(|i| at(face[i], front)), Part::Front);
    for [tip_a, tip_b, root_b, root_a] in ARMS {
        let arm = [tip_a, tip_b, root_b, root_a].map(|i| at(face[i], front));
        mark.quad(arm, Part::Front);
        // The arm's three outer edges, clockwise.
        for [a, b] in [[root_a, tip_a], [tip_a, tip_b], [tip_b, root_b]] {
            let strip = |outer: [Point; 2], z_outer: f64, inner: [Point; 2], z_inner: f64| {
                [
                    at(outer[0], z_outer),
                    at(outer[1], z_outer),
                    at(inner[1], z_inner),
                    at(inner[0], z_inner),
                ]
            };
            let rim = [OUTLINE[a], OUTLINE[b]];
            mark.quad(strip(rim, edge, [face[a], face[b]], front), Part::Bevel);
            mark.quad(strip(rim, back, rim, edge), Part::Side);
        }
    }
    mark.model.normals.push(LIT);
    mark.model
}

#[derive(Default)]
struct Mark {
    model: LogoModel,
}

impl Mark {
    /// Two triangles over corners given clockwise as seen from outside. Both end on the same
    /// corner: the shell takes a triangle's fade from its last one.
    fn quad(&mut self, corners: [Vector; 4], part: Part) {
        let rgb = shade(corners, part);
        let [a, b, c, d] = corners.map(|corner| self.vertex(corner));
        for corners in [[b, c, a], [c, d, a]] {
            self.model.triangles.push(Triangle {
                rgb,
                normal: 0,
                corners,
            });
        }
    }

    fn vertex(&mut self, point: Vector) -> u16 {
        let own = placed(point);
        let known = self.model.vertices.iter().position(|v| *v == own);
        known.unwrap_or_else(|| {
            self.model.vertices.push(own);
            self.model.vertices.len() - 1
        }) as u16
    }
}

/// A point of the mark as the vertex the file holds: turned back by the shell's own turn.
fn placed(point: Vector) -> [i16; 3] {
    let seen = add(seen(point.map(|v| v * SCALE)), MOVE);
    turn(transpose(shell_turn()), seen).map(|v| v.round() as i16)
}

/// The colour of a face: the cyan mark under a cool light, its low right sides lit by the lamp.
fn shade([a, b, c, d]: [Vector; 4], part: Part) -> [u8; 3] {
    let centre: Vector = std::array::from_fn(|i| (a[i] + b[i] + c[i] + d[i]) / 4.0);
    let reach = (centre[0] * centre[0] + centre[1] * centre[1]).sqrt() / 50.0;
    let normal = seen(unit(cross(sub(d, b), sub(c, a))));
    let facing = |from: Vector| dot(normal, unit(from)).max(0.0);
    let colour = match part {
        Part::Front => {
            let level = 1.08 - 0.50 * reach - 0.10 * centre[1] / 34.0;
            let heart = (0.42 - reach).max(0.0);
            add(scale(CYAN, level), scale([90.0, 60.0, 40.0], heart))
        }
        Part::Bevel | Part::Side => {
            let bevel = f64::from(u8::from(part == Part::Bevel));
            let cool = facing(COOL_FROM);
            // Only what clearly turns to the lamp gets warm, a grazing face would go muddy.
            let lamp = ((facing(LAMP_FROM) - 0.25) / 0.75).max(0.0);
            let glint = scale(GLINT, 0.8 * bevel * cool * cool * cool);
            let warm = scale(LAMP, lamp * (1.45 - 0.60 * reach) * (1.0 + 0.35 * bevel));
            let shadow = 0.20 * (1.0 - 3.0 * lamp).max(0.0);
            add(add(scale(CYAN, shadow + 0.75 * cool), glint), warm)
        }
    };
    colour.map(|v| v.round().clamp(0.0, 255.0) as u8)
}

/// The outline moved inwards by `by`.
fn inset(by: f64) -> [Point; 12] {
    std::array::from_fn(|i| {
        let (before, here, after) = (OUTLINE[(i + 11) % 12], OUTLINE[i], OUTLINE[(i + 1) % 12]);
        let inward = |from: Point, to: Point| {
            let [dx, dy] = [to[0] - from[0], to[1] - from[1]];
            let length = (dx * dx + dy * dy).sqrt();
            [-dy / length, dx / length]
        };
        let (m, n) = (inward(before, here), inward(here, after));
        let k = by / (1.0 + m[0] * n[0] + m[1] * n[1]);
        [here[0] + k * (m[0] + n[0]), here[1] + k * (m[1] + n[1])]
    })
}

fn seen(point: Vector) -> Vector {
    turn(product(pitch(PITCH), yaw(YAW)), point)
}

fn shell_turn() -> Matrix {
    product(pitch(SHELL_PITCH), yaw(SHELL_YAW))
}

fn pitch([s, c]: [f64; 2]) -> Matrix {
    [[1.0, 0.0, 0.0], [0.0, c, -s], [0.0, s, c]]
}

fn yaw([s, c]: [f64; 2]) -> Matrix {
    [[c, 0.0, s], [0.0, 1.0, 0.0], [-s, 0.0, c]]
}

fn transpose(m: Matrix) -> Matrix {
    std::array::from_fn(|i| std::array::from_fn(|j| m[j][i]))
}

fn product(a: Matrix, b: Matrix) -> Matrix {
    let columns = transpose(b);
    a.map(|row| columns.map(|column| dot(row, column)))
}

fn turn(m: Matrix, v: Vector) -> Vector {
    m.map(|row| dot(row, v))
}

fn dot(a: Vector, b: Vector) -> f64 {
    a[0] * b[0] + a[1] * b[1] + a[2] * b[2]
}

fn cross(a: Vector, b: Vector) -> Vector {
    [
        a[1] * b[2] - a[2] * b[1],
        a[2] * b[0] - a[0] * b[2],
        a[0] * b[1] - a[1] * b[0],
    ]
}

fn add(a: Vector, b: Vector) -> Vector {
    std::array::from_fn(|i| a[i] + b[i])
}

fn sub(a: Vector, b: Vector) -> Vector {
    std::array::from_fn(|i| a[i] - b[i])
}

fn scale(a: Vector, k: f64) -> Vector {
    a.map(|v| v * k)
}

fn unit(a: Vector) -> Vector {
    scale(a, 1.0 / dot(a, a).sqrt())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_shipped_logo_is_what_make_writes() {
        assert!(psoxide_x().encode().unwrap() == PSOXIDE_LOGO);
    }

    #[test]
    fn neighbouring_faces_share_their_corners() {
        // Every edge between two faces is the same two vertices in both, so no gap can show.
        // Only the open back, one edge a side, has edges with one face.
        let model = psoxide_x();
        let edges = |t: &Triangle| {
            let [a, b, c] = t.corners;
            [(a, b), (b, c), (c, a)]
        };
        let all: Vec<_> = model.triangles.iter().flat_map(edges).collect();
        let open = all.iter().filter(|&&(a, b)| !all.contains(&(b, a))).count();
        assert_eq!(open, OUTLINE.len());
    }

    #[test]
    fn apply_changes_only_the_logo() {
        let dir = std::env::temp_dir().join(format!("psx-bootlogo-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let (input, out) = (dir.join("in.bin"), dir.join("out.bin"));
        let mut disc = psx_iso::IsoBuilder::new()
            .system_area(vec![0; 16 * 2048])
            .unwrap();
        disc.add_file("PSX.EXE", vec![7; 9000]);
        let before = disc.build_bin();
        fs::write(&input, &before).unwrap();
        let note = apply(&input, &out, BOOT_TEXT, PSOXIDE_LOGO.to_vec()).unwrap();
        assert!(note.contains("every other byte"), "{note}");
        assert!(fs::read(&input).unwrap() == before);
        assert!(apply(&input, &out, BOOT_TEXT, PSOXIDE_LOGO.to_vec()).is_err());

        let mut after = fs::read(&out).unwrap();
        after[20 * RAW_SECTOR_SIZE + 100] ^= 1;
        fs::write(&out, after).unwrap();
        assert!(compare(&input, &out).unwrap_err().contains("sector 20"));
        fs::remove_dir_all(dir).unwrap();
    }
}
