// SPDX-License-Identifier: GPL-3.0-or-later
//! Bounded, display-independent inspection of retained file versions.
use serde::{Deserialize, Serialize};

pub const MAX_TEXT_BYTES: u64 = 256 * 1024;
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Version {
    pub operation: u64,
    pub at: u64,
    pub available: bool,
    pub outcome: String,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Difference {
    pub old_label: String,
    pub new_label: String,
    pub text: String,
}
/// Linear-space diff: common prefix/suffix remain context, the changed middle
/// is shown exactly. Refuse binary and large inputs rather than truncating a
/// comparison into a misleading claim of equality.
pub fn compare(old: &[u8], new: &[u8]) -> Result<String, String> {
    if old.len().max(new.len()) as u64 > MAX_TEXT_BYTES {
        return Err("Text comparison is limited to 256 KiB per version.".into());
    }
    if old.contains(&0) || new.contains(&0) {
        return Err("This version contains binary data; text comparison is unavailable.".into());
    }
    let a = std::str::from_utf8(old).map_err(|_| "The kept version is not UTF-8 text.")?;
    let b = std::str::from_utf8(new).map_err(|_| "The current version is not UTF-8 text.")?;
    if a == b {
        return Ok("The contents are identical.".into());
    }
    let a: Vec<_> = a.split_inclusive('\n').collect();
    let b: Vec<_> = b.split_inclusive('\n').collect();
    let prefix = a.iter().zip(&b).take_while(|(a, b)| a == b).count();
    let suffix = a[prefix..]
        .iter()
        .rev()
        .zip(b[prefix..].iter().rev())
        .take_while(|(a, b)| a == b)
        .count();
    let start = prefix.saturating_sub(3);
    let a_end = a.len() - suffix;
    let b_end = b.len() - suffix;
    let tail = suffix.min(3);
    let mut out = format!(
        "@@ -{},{} +{},{} @@\n",
        if a.is_empty() { 0 } else { start + 1 },
        a_end + tail - start,
        if b.is_empty() { 0 } else { start + 1 },
        b_end + tail - start
    );
    for (mark, lines) in [
        (' ', &a[start..prefix]),
        ('-', &a[prefix..a_end]),
        ('+', &b[prefix..b_end]),
        (' ', &b[b_end..b_end + tail]),
    ] {
        for line in lines {
            out.push(mark);
            out.push_str(line);
            if !line.ends_with('\n') {
                out.push_str("\n\\ No newline at end of file\n");
            }
        }
    }
    Ok(out)
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn empty_versions_have_valid_zero_line_ranges() {
        assert_eq!(compare(b"", b"line\n").unwrap(), "@@ -0,0 +1,1 @@\n+line\n");
        assert_eq!(compare(b"line\n", b"").unwrap(), "@@ -1,1 +0,0 @@\n-line\n");
    }
    #[test]
    fn changes_are_exact_and_bounded() {
        assert_eq!(
            compare(b"a\nb\nc\n", b"a\nx\nc\n").unwrap(),
            "@@ -1,3 +1,3 @@\n a\n-b\n+x\n c\n"
        );
        assert!(compare(b"a\0", b"a").is_err());
        assert!(compare(&vec![b'a'; MAX_TEXT_BYTES as usize + 1], b"").is_err());
    }
    #[test]
    fn missing_final_newline_is_a_change() {
        let diff = compare(b"a\n", b"a").unwrap();
        assert!(diff.contains("-a\n+a\n\\ No newline"));
    }
}
