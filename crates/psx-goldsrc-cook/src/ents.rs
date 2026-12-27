// SPDX-License-Identifier: GPL-2.0-or-later
//! The entity text of a map: `"key" "value"` pairs and the angles in them.

/// Pull `"key" "value"` from one entity text block.
#[must_use]
pub fn ent_value<'a>(block: &'a str, key: &str) -> Option<&'a str> {
    let pat = ["\"", key, "\""].concat();
    let i = block.find(&pat)? + pat.len();
    let rest = &block[i..];
    let a = rest.find('"')? + 1;
    let b = rest[a..].find('"')? + a;
    Some(&rest[a..b])
}

/// Three numbers with spaces between.
#[must_use]
pub fn parse_vec3(s: &str) -> Option<[f32; 3]> {
    let mut it = s.split_whitespace();
    Some([
        it.next()?.parse().ok()?,
        it.next()?.parse().ok()?,
        it.next()?.parse().ok()?,
    ])
}

/// Reproduce the engine's ordered `angle`/`angles` key dispatch.
///
/// GoldSrc rewrites the legacy singular key to an `angles` key as it is
/// delivered to the game DLL. A non-negative singular value replaces yaw but
/// preserves the pitch/roll accumulated so far; -1/-2 are the old up/down
/// sentinels. Since duplicate keys are legal, the last key in entity-lump
/// order wins. Looking either key up independently loses all three rules.
#[must_use]
pub fn ent_angles_degrees(block: &str) -> Option<[f32; 3]> {
    let mut angles = [0.0; 3];
    let mut found = false;
    iter_ent_pairs(block, |key, value| match key {
        "angles" => {
            if let Some(parsed) = parse_vec3(value) {
                angles = parsed;
                found = true;
            }
        }
        "angle" => {
            let Ok(angle) = value.parse::<f32>() else {
                return;
            };
            angles = if angle >= 0.0 {
                [angles[0], angle, angles[2]]
            } else if angle == -1.0 {
                [-90.0, 0.0, 0.0]
            } else if angle == -2.0 {
                [90.0, 0.0, 0.0]
            } else {
                [0.0; 3]
            };
            found = true;
        }
        _ => {}
    });
    found.then_some(angles)
}

/// An entity's yaw in degrees.
#[must_use]
pub fn ent_yaw_degrees(block: &str) -> Option<f32> {
    ent_angles_degrees(block).map(|angles| angles[1])
}

/// GoldSrc `SetMovedir`: turn the effective Euler angles into a forward
/// vector before the owning entity class clears its visual angles.
#[must_use]
pub fn ent_move_dir(block: &str) -> [f32; 3] {
    let [pitch, yaw, _] = ent_angles_degrees(block).unwrap_or([0.0; 3]);
    let (sp, cp) = pitch.to_radians().sin_cos();
    let (sy, cy) = yaw.to_radians().sin_cos();
    [cp * cy, cp * sy, -sp]
}

/// A yaw in degrees as the guest's angle (4096 to the turn, 0 along +Z).
#[must_use]
pub fn hl_yaw_to_world_q12(deg: f32) -> i32 {
    // HL yaw 0 = +X, yaw 90 = +Y. World is [HL X, HL Z, HL Y], and this
    // runtime's yaw 0 forward is +world Z, so HL degrees map to 90 - yaw.
    (((90.0 - deg) / 360.0 * 4096.0).round() as i32) & 0xfff
}

/// Pack a studio prop's complete authored transform without growing PropRec.
/// Low 12 bits retain the existing world yaw, bits 12..15 retain body, and the
/// formerly-unused upper half stores reflected GoldSrc pitch/roll as q8 turns.
#[must_use]
pub fn pack_prop_orientation(angles: [f32; 3], body: u8) -> i32 {
    let q8 = |degrees: f32| ((-degrees * 256.0 / 360.0).round() as i32 & 0xff) as u32;
    let yaw = hl_yaw_to_world_q12(angles[1]) as u32;
    (yaw | ((body.min(15) as u32) << 12) | (q8(angles[0]) << 16) | (q8(angles[2]) << 24)) as i32
}

/// Calls `f` with every key and value of an entity block.
pub fn iter_ent_pairs(block: &str, mut f: impl FnMut(&str, &str)) {
    let mut rest = block;
    while let Some(k0) = rest.find('"') {
        let rest1 = &rest[k0 + 1..];
        let Some(k1) = rest1.find('"') else {
            break;
        };
        let key = &rest1[..k1];
        let rest2 = &rest1[k1 + 1..];
        let Some(v0) = rest2.find('"') else {
            break;
        };
        let rest3 = &rest2[v0 + 1..];
        let Some(v1) = rest3.find('"') else {
            break;
        };
        let value = &rest3[..v1];
        f(key, value);
        rest = &rest3[v1 + 1..];
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hl_yaw_maps_to_world_forward_axes() {
        assert_eq!(hl_yaw_to_world_q12(90.0), 0);
        assert_eq!(hl_yaw_to_world_q12(0.0), 1024);
        assert_eq!(hl_yaw_to_world_q12(180.0), 3072);
        assert_eq!(hl_yaw_to_world_q12(270.0), 2048);
    }

    #[test]
    fn ordered_legacy_angle_keys_match_goldsrc_dispatch() {
        assert_eq!(
            ent_angles_degrees(r#"{ "angles" "180 60 30" "angle" "129" }"#),
            Some([180.0, 129.0, 30.0]),
            "later non-negative angle replaces yaw but preserves pitch/roll"
        );
        assert_eq!(
            ent_angles_degrees(r#"{ "angle" "45" "angles" "10 20 30" }"#),
            Some([10.0, 20.0, 30.0]),
            "a later plural key overwrites the earlier legacy key"
        );
        assert_eq!(
            ent_angles_degrees(r#"{ "angles" "1 2 3" "angle" "-1" }"#),
            Some([-90.0, 0.0, 0.0])
        );
        let down = ent_move_dir(r#"{ "angle" "-2" }"#);
        assert!(down[0].abs() < 0.0001 && down[1].abs() < 0.0001 && down[2] < -0.9999);
    }

    #[test]
    fn prop_orientation_uses_existing_upper_word_for_pitch_and_roll() {
        assert_eq!(
            pack_prop_orientation([180.0, 129.0, 90.0], 3) as u32,
            0xc080_3e44
        );
    }
}
