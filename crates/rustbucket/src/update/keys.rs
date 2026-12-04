//! The public keys a build trusts, as `update-key.pub` lists them. Shared by
//! `build.rs`, which compiles them in, and the update code.
//!
//! The file holds one or more minisign public keys, one per line, all
//! trusted. A line that starts with `untrusted comment:` (what `minisign -G`
//! writes above a key) or `#` is a comment, and blank lines are skipped. So
//! a rotation appends the new key's file to the old one's.

/// The keys of `text`, in order. A line that is not a comment and not a
/// minisign public key is an error, so a broken file fails the build instead
/// of trusting fewer keys. `build.rs` reads the file; the binary reads the
/// list it compiled in.
#[cfg_attr(not(test), allow(dead_code))]
pub fn parse(text: &str) -> Result<Vec<String>, String> {
    let mut keys = Vec::new();
    for (number, line) in text.lines().enumerate() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') || line.starts_with("untrusted comment:") {
            continue;
        }
        if !is_key(line) {
            return Err(format!(
                "line {} is not a minisign public key: {line:?}",
                number + 1
            ));
        }
        if !keys.iter().any(|key| key == line) {
            keys.push(line.to_string());
        }
    }
    Ok(keys)
}

/// The keys of a list in one string: commas or whitespace between them.
pub fn split(list: &str) -> Vec<String> {
    list.split(|c: char| c == ',' || c.is_whitespace())
        .filter(|key| !key.is_empty())
        .map(str::to_string)
        .collect()
}

/// A minisign Ed25519 public key in base64: 42 bytes, 56 characters, the
/// algorithm `Ed` first, which base64 spells `RW`.
fn is_key(text: &str) -> bool {
    text.len() == 56
        && text.starts_with("RW")
        && text
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'+' || b == b'/' || b == b'=')
}

#[cfg(test)]
mod tests {
    use super::*;

    const A: &str = "RWRSQlRTVEVTVHm1Vi6P5lT5QHixEuipi6eQH4U65pW+1+DjkQutBJZk";
    const B: &str = "RWQf6LRCGA9i53mlYecO4IzT51TGPpvWucNSCh1CBM0QTaLn73Y7GFO3";

    #[test]
    fn every_key_of_the_file_is_trusted_and_comments_are_skipped() {
        let one = format!("untrusted comment: minisign public key 1\n{A}\n");
        assert_eq!(parse(&one).unwrap(), [A]);
        let rotated = format!(
            "untrusted comment: minisign public key 1\n{A}\n\n# the next key\n\
             untrusted comment: minisign public key 2\n{B}\n{A}\n"
        );
        assert_eq!(parse(&rotated).unwrap(), [A, B]);
        assert!(parse("untrusted comment: nothing\n").unwrap().is_empty());
    }

    #[test]
    fn a_line_that_is_no_key_fails() {
        let error = parse(&format!("{A}\nnot a key\n")).unwrap_err();
        assert!(error.contains("line 2"), "{error}");
        assert!(parse(&A[..55]).is_err());
    }

    #[test]
    fn a_list_splits_on_commas_and_whitespace() {
        assert_eq!(split(&format!(" {A}, {B}\n")), [A, B]);
        assert!(split("").is_empty());
    }
}
