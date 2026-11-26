use std::cmp::Ordering;

use crate::model::{Candidate, Quality};

/// How far below a lossy claim a measured bitrate may sit before the download
/// is treated as a lie. The claim describes the source container while the
/// measured value comes from the remuxed file, and the muxing overhead that
/// separates them is absolute rather than proportional, so a fixed slack covers
/// the whole class of remuxing sources.
pub const BITRATE_TOLERANCE_KBPS: u32 = 3;

pub fn compare_quality(a: &Candidate, b: &Candidate) -> Ordering {
    match (a.quality.lossless, b.quality.lossless) {
        (true, false) => return Ordering::Greater,
        (false, true) => return Ordering::Less,
        _ => {}
    }
    if a.quality.lossless {
        cmp_opt_desc(a.quality.bit_depth, b.quality.bit_depth)
            .then_with(|| cmp_opt_desc(a.quality.sample_rate, b.quality.sample_rate))
    } else {
        cmp_opt_desc(a.quality.bitrate_kbps, b.quality.bitrate_kbps)
            .then_with(|| cmp_opt_desc(a.quality.sample_rate, b.quality.sample_rate))
    }
}

fn cmp_opt_desc<T: Ord>(a: Option<T>, b: Option<T>) -> Ordering {
    match (a, b) {
        (Some(x), Some(y)) => x.cmp(&y),
        (Some(_), None) => Ordering::Greater,
        (None, Some(_)) => Ordering::Less,
        (None, None) => Ordering::Equal,
    }
}

/// Whether a measured file falls short of the quality a source claimed.
///
/// A lossy download never satisfies a lossless claim, while lossless audio always
/// beats a lossy claim. Within one family only a real downgrade counts: lossless
/// compares bit depth and sample rate exactly, lossy compares bitrate with
/// [`BITRATE_TOLERANCE_KBPS`] of slack for container overhead between the claim
/// and the remuxed measurement. A field missing on either side is unknown
/// rather than worse, so it never rejects a download on its own.
pub fn is_worse_than_claim(measured: &Quality, claimed: &Quality) -> bool {
    match (measured.lossless, claimed.lossless) {
        (false, true) => true,
        (true, false) => false,
        (true, true) => {
            worse_u8(measured.bit_depth, claimed.bit_depth)
                || worse_u32(measured.sample_rate, claimed.sample_rate)
        }
        (false, false) => {
            bitrate_worse(measured.bitrate_kbps, claimed.bitrate_kbps)
                || worse_u32(measured.sample_rate, claimed.sample_rate)
        }
    }
}

fn worse_u8(measured: Option<u8>, claimed: Option<u8>) -> bool {
    matches!((measured, claimed), (Some(measured), Some(claimed)) if measured < claimed)
}

fn worse_u32(measured: Option<u32>, claimed: Option<u32>) -> bool {
    matches!((measured, claimed), (Some(measured), Some(claimed)) if measured < claimed)
}

fn bitrate_worse(measured: Option<u32>, claimed: Option<u32>) -> bool {
    matches!(
        (measured, claimed),
        (Some(measured), Some(claimed)) if measured + BITRATE_TOLERANCE_KBPS < claimed
    )
}

#[cfg(test)]
mod tests {
    use super::is_worse_than_claim;
    use crate::model::{Container, Quality};

    /// The lossy Opus shape YouTube hands over: a bitrate claimed from the
    /// source container and one measured from the remuxed file.
    fn lossy(bitrate_kbps: Option<u32>) -> Quality {
        Quality {
            lossless: false,
            container: Container::Opus,
            bit_depth: None,
            sample_rate: Some(48000),
            bitrate_kbps,
        }
    }

    #[test]
    fn container_overhead_below_the_claim_is_not_worse() {
        // The WebM claim sits ~1.8 kbps above the remuxed Ogg measurement;
        // that gap is container overhead, not a downgrade.
        assert!(!is_worse_than_claim(&lossy(Some(129)), &lossy(Some(131))));
    }

    #[test]
    fn a_genuine_downgrade_is_still_worse() {
        assert!(is_worse_than_claim(&lossy(Some(128)), &lossy(Some(320))));
    }

    #[test]
    fn three_kbps_below_the_claim_is_not_worse() {
        assert!(!is_worse_than_claim(&lossy(Some(130)), &lossy(Some(133))));
    }

    #[test]
    fn four_kbps_below_the_claim_is_worse() {
        assert!(is_worse_than_claim(&lossy(Some(129)), &lossy(Some(133))));
    }
}

pub fn rank_candidates(candidates: &[Candidate]) -> Vec<Candidate> {
    let has_lossless = candidates.iter().any(|c| c.quality.lossless);
    let mut kept: Vec<Candidate> = candidates
        .iter()
        .filter(|c| !has_lossless || c.quality.lossless)
        .cloned()
        .collect();
    kept.sort_by(|a, b| compare_quality(b, a));
    kept
}
