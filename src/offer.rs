//! WebKit may advertise HEVC with just "level-id=93;tx-mode=SRST". str0m
//! parses profile/tier/level as a tuple, so expand the RFC 7798 §7.1 defaults
//! before matching. Only touch H265 payload types in their own media section.
use std::borrow::Cow;

use crate::Error;

pub(super) fn prepare(sdp: &str) -> Result<Cow<'_, str>, Error> {
    if sdp.len() > 65536 || sdp.contains('\0') {
        return Err(Error::InvalidOffer);
    }
    let mut sections = sdp.split("\nm=");
    let session = sections.next().ok_or(Error::InvalidOffer)?;
    let mut changed = false;
    let mut output = String::with_capacity(sdp.len());
    output.push_str(session.trim_end_matches('\r'));
    output.push_str("\r\n");
    for (index, section) in sections.enumerate() {
        let section = section.trim_end_matches('\r');
        if index >= 2 || section.lines().filter(|l| l.starts_with("a=mid:")).count() != 1 {
            return Err(Error::InvalidOffer);
        }
        let mut hevc = Vec::new();
        if section.starts_with("video ") {
            for line in section.lines() {
                if let Some((pt, codec)) = line
                    .strip_prefix("a=rtpmap:")
                    .and_then(|p| p.split_once(' '))
                    && codec.trim().eq_ignore_ascii_case("H265/90000")
                {
                    hevc.push(pt.parse::<u8>().map_err(|_| Error::InvalidOffer)?);
                }
            }
        }
        output.push_str("m=");
        for line in section.lines() {
            output.push_str(line);
            if let Some((id, args)) = line.strip_prefix("a=fmtp:").and_then(|p| p.split_once(' '))
                && let Ok(pt) = id.parse::<u8>()
                && let Some(pos) = hevc.iter().position(|v| *v == pt)
            {
                hevc.swap_remove(pos);
                for (key, default) in [("profile-id", "1"), ("tier-flag", "0"), ("level-id", "93")]
                {
                    if !args
                        .split(';')
                        .filter_map(|a| a.split_once('='))
                        .any(|(k, _)| k.trim().eq_ignore_ascii_case(key))
                    {
                        output.push_str(&format!(";{key}={default}"));
                        changed = true;
                    }
                }
            }
            output.push_str("\r\n");
        }
        for pt in hevc {
            output.push_str(&format!(
                "a=fmtp:{pt} profile-id=1;tier-flag=0;level-id=93\r\n"
            ));
            changed = true;
        }
    }
    Ok(if changed {
        Cow::Owned(output)
    } else {
        Cow::Borrowed(sdp)
    })
}
