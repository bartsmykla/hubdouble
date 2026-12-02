use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;

const ED25519_LEN: usize = 32;

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct PublicKey {
    pub(crate) key: String,
    pub(crate) comment: Option<String>,
}

struct Reader<'b>(&'b [u8]);

impl<'b> Reader<'b> {
    fn string(&mut self) -> Option<&'b [u8]> {
        let (len, rest) = self.0.split_first_chunk::<4>()?;
        let len = usize::try_from(u32::from_be_bytes(*len)).ok()?;
        let (value, rest) = rest.split_at_checked(len)?;
        self.0 = rest;
        Some(value)
    }

    fn number(&mut self) -> Option<&'b [u8]> {
        let value = self.string()?;
        let positive = value.first().is_some_and(|b| b & 0x80 == 0);
        let minimal = value.first() != Some(&0) || value.get(1).is_some_and(|b| b & 0x80 != 0);
        (positive && minimal).then_some(value)
    }

    fn point(&mut self, curve: &str) -> Option<()> {
        let field = match curve {
            "nistp256" => 32,
            "nistp384" => 48,
            "nistp521" => 66,
            _ => return None,
        };
        let name = self.string()?;
        let point = self.string()?;
        (name == curve.as_bytes() && point.len() == 1 + 2 * field && point.first() == Some(&4))
            .then_some(())
    }

    fn ed25519(&mut self) -> Option<()> {
        (self.string()?.len() == ED25519_LEN).then_some(())
    }
}

fn well_formed(kind: &str, blob: &[u8]) -> bool {
    let mut reader = Reader(blob);
    if reader.string() != Some(kind.as_bytes()) {
        return false;
    }
    let fields = match kind {
        "ssh-rsa" => reader.number().and_then(|_| reader.number()).map(|_| ()),
        "ssh-ed25519" => reader.ed25519(),
        "sk-ssh-ed25519@openssh.com" => reader.ed25519().and_then(|()| reader.string().map(|_| ())),
        "sk-ecdsa-sha2-nistp256@openssh.com" => reader
            .point("nistp256")
            .and_then(|()| reader.string().map(|_| ())),
        _ => kind
            .strip_prefix("ecdsa-sha2-")
            .and_then(|curve| reader.point(curve)),
    };
    fields.is_some() && reader.0.is_empty()
}

/// Reads one line of the `OpenSSH` public key format: an algorithm, the key in base64 and an
/// optional comment. A DSA key is refused, as GitHub has taken none since 2022.
pub(crate) fn parse(text: &str) -> Option<PublicKey> {
    let line = text.trim();
    if line.contains(['\n', '\r']) {
        return None;
    }
    let mut fields = line.split_ascii_whitespace();
    let kind = fields.next()?;
    let encoded = fields.next()?;
    let blob = STANDARD.decode(encoded).ok()?;
    if !well_formed(kind, &blob) {
        return None;
    }
    let comment = fields.collect::<Vec<_>>().join(" ");
    Some(PublicKey {
        key: format!("{kind} {encoded}"),
        comment: (!comment.is_empty()).then_some(comment),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn string(out: &mut Vec<u8>, value: &[u8]) {
        out.extend_from_slice(&u32::try_from(value.len()).expect("length").to_be_bytes());
        out.extend_from_slice(value);
    }

    fn line(kind: &str, fields: &[&[u8]]) -> String {
        let mut blob = Vec::new();
        string(&mut blob, kind.as_bytes());
        for field in fields {
            string(&mut blob, field);
        }
        format!("{kind} {}", STANDARD.encode(blob))
    }

    #[test]
    fn a_key_of_each_algorithm_github_takes_is_read_without_its_comment() {
        // Given one key of each algorithm, as ssh-keygen writes them
        let point = |len: usize| [vec![4_u8], vec![7; 2 * len]].concat();
        let keys = [
            line("ssh-ed25519", &[&[1; 32]]),
            line("ssh-rsa", &[&[1, 0, 1], &[0, 0x80, 1, 2]]),
            line("ecdsa-sha2-nistp256", &[b"nistp256", &point(32)]),
            line("ecdsa-sha2-nistp384", &[b"nistp384", &point(48)]),
            line("ecdsa-sha2-nistp521", &[b"nistp521", &point(66)]),
            line("sk-ssh-ed25519@openssh.com", &[&[1; 32], b"ssh:"]),
            line(
                "sk-ecdsa-sha2-nistp256@openssh.com",
                &[b"nistp256", &point(32), b"ssh:"],
            ),
        ];

        for key in keys {
            // When it is read with a comment and surrounding space
            let parsed = parse(&format!("  {key} sam@laptop home\n"));

            // Then the key is the algorithm and the base64 part, and the comment is apart
            let parsed = parsed.unwrap_or_else(|| panic!("{key}"));
            assert_eq!(parsed.key, key);
            assert_eq!(parsed.comment.as_deref(), Some("sam@laptop home"));
        }
    }

    #[test]
    fn a_text_that_is_no_public_key_is_refused() {
        // Given texts that are no key GitHub takes
        let good = line("ssh-ed25519", &[&[1; 32]]);
        let blob = good.split(' ').nth(1).expect("blob");
        let refused = [
            String::new(),
            "ssh-ed25519".to_owned(),
            "ssh-ed25519 not-base64!".to_owned(),
            format!("ssh-rsa {blob}"),
            format!("{good}\n{good}"),
            line("ssh-ed25519", &[&[1; 31]]),
            line("ssh-ed25519", &[&[1; 32], b"more"]),
            line("ssh-rsa", &[&[1, 0, 1]]),
            line("ssh-rsa", &[&[1, 0, 1], &[0x80, 1]]),
            line("ssh-dss", &[&[1], &[1], &[1], &[1]]),
            line("ecdsa-sha2-nistp256", &[b"nistp384", &[4; 65]]),
            line("ecdsa-sha2-nistp256", &[b"nistp256", &[4; 64]]),
            line("ssh-unknown", &[&[1; 32]]),
            "-----BEGIN OPENSSH PRIVATE KEY-----".to_owned(),
        ];

        for text in refused {
            // When it is read
            // Then it is no key
            assert_eq!(parse(&text), None, "{text}");
        }
    }
}
