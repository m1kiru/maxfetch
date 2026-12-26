use std::cmp::Ordering;

use crate::model::{Candidate, Quality};

/// How far below a lossy claim a measured bitrate may sit before the download
/// is treated as a lie.
///
/// A source that measures its own output reports the bitrate of the file on
/// disk, so the claim and the measurement are two probes of the same bytes and
/// only whole-kbps rounding separates them. A source that still claims from
/// metadata is rounded the same way. One kbps covers both.
pub const BITRATE_TOLERANCE_KBPS: u32 = 1;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Criterion {
    Lossless,
    BitDepth,
    Bitrate,
    SampleRate,
    Tie,
}

pub fn compare_quality(a: &Candidate, b: &Candidate) -> Ordering {
    quality_decision(&a.quality, &b.quality).0
}

pub(crate) fn quality_decision(a: &Quality, b: &Quality) -> (Ordering, Criterion) {
    if a.lossless != b.lossless {
        return (a.lossless.cmp(&b.lossless), Criterion::Lossless);
    }
    // Option orders a known value above an unknown one.
    let primary = if a.lossless {
        (a.bit_depth.cmp(&b.bit_depth), Criterion::BitDepth)
    } else {
        (a.bitrate_kbps.cmp(&b.bitrate_kbps), Criterion::Bitrate)
    };
    if primary.0 != Ordering::Equal {
        return primary;
    }
    if a.sample_rate != b.sample_rate {
        return (a.sample_rate.cmp(&b.sample_rate), Criterion::SampleRate);
    }
    (Ordering::Equal, Criterion::Tie)
}

/// Whether a measured file falls short of the quality a source claimed.
///
/// A lossy download never satisfies a lossless claim, while lossless audio always
/// beats a lossy claim. Within one family only a real downgrade counts: lossless
/// compares bit depth and sample rate exactly, lossy compares bitrate with
/// [`BITRATE_TOLERANCE_KBPS`] of slack for the rounding both sides do. A field
/// missing on either side is unknown rather than worse, so it never rejects a
/// download on its own.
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
    fn a_genuine_downgrade_is_still_worse() {
        assert!(is_worse_than_claim(&lossy(Some(128)), &lossy(Some(320))));
    }

    #[test]
    fn one_kbps_below_the_claim_is_not_worse() {
        assert!(!is_worse_than_claim(&lossy(Some(132)), &lossy(Some(133))));
    }

    #[test]
    fn two_kbps_below_the_claim_is_worse() {
        assert!(is_worse_than_claim(&lossy(Some(131)), &lossy(Some(133))));
    }

    #[test]
    fn a_measured_claim_never_contradicts_its_own_probe() {
        let measured = lossy(Some(129));
        assert!(!is_worse_than_claim(&measured, &measured));
    }
}

pub fn rank_candidates(candidates: &[Candidate]) -> Vec<Candidate> {
    let mut ranked = candidates.to_vec();
    ranked.sort_by(|a, b| compare_quality(b, a));
    ranked
}
