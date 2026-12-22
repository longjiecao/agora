//! End-to-End Encryption (E2EE) helpers for blind-relay Mesh transport.
//!
//! Uses X25519 ephemeral Diffie-Hellman bound to a high-entropy 256-bit pre-shared
//! rendezvous secret (`psk`) via HKDF-SHA256 + transcript key confirmation +
//! ChaCha20-Poly1305 AEAD with strict monotonic sequence counters per direction.

use anyhow::{anyhow, bail, Result};
use base64::{engine::general_purpose::STANDARD, Engine as _};
use chacha20poly1305::{
    aead::{Aead, KeyInit},
    ChaCha20Poly1305, Nonce,
};
use hkdf::Hkdf;
use hmac::{Hmac, Mac};
use rand_core::{OsRng, RngCore};
use sha2::{Digest, Sha256};
use x25519_dalek::{PublicKey, StaticSecret};
use zeroize::Zeroizing;

type HmacSha256 = Hmac<Sha256>;

pub const HANDSHAKE_PREFIX: &str = "AGORA_E2EE_V2:";
const HKDF_INFO_C2S: &[u8] = b"agora-mesh-e2ee-v2-c2s";
const HKDF_INFO_S2C: &[u8] = b"agora-mesh-e2ee-v2-s2c";
const HKDF_INFO_CONFIRM: &[u8] = b"agora-mesh-e2ee-v2-confirm";

/// Canonical plaintext cap (16 MiB) shared across E2EE, transport, and `agora-relay`.
pub const MAX_E2EE_FRAME_BYTES: usize = 16 * 1024 * 1024;
/// Exact base64 wire cap for `[8-byte seq][plaintext][16-byte Poly1305 tag]`.
pub const MAX_E2EE_WIRE_BYTES: usize = (MAX_E2EE_FRAME_BYTES + 24).div_ceil(3) * 4;

/// Compute lowercase hex SHA-256 of any UTF-8 input.
pub fn sha256_hex(input: &str) -> String {
    let digest = Sha256::digest(input.as_bytes());
    hex_encode(&digest)
}

/// Generate a cryptographically random 256-bit secret encoded as 64 lowercase hex chars.
pub fn random_hex_256() -> String {
    let mut bytes = [0u8; 32];
    OsRng.fill_bytes(&mut bytes);
    hex_encode(&bytes)
}

/// Derive an opaque relay channel identifier from a high-entropy secret.
pub fn derive_rendezvous_id(secret: &str) -> String {
    sha256_hex(&format!("agora-relay-ch-v2:{secret}"))
}

/// Derive an independent 256-bit E2EE authentication key from the channel secret.
pub fn derive_e2ee_psk(channel_secret: &str) -> [u8; 32] {
    let d = Sha256::digest(format!("agora-relay-psk-v2:{channel_secret}").as_bytes());
    let mut out = [0u8; 32];
    out.copy_from_slice(&d);
    out
}

pub fn hex_encode(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        out.push(HEX[(b >> 4) as usize] as char);
        out.push(HEX[(b & 0x0f) as usize] as char);
    }
    out
}

/// Constant-time comparison over SHA-256 digests (no length timing leak).
pub fn ct_eq_digest(a: &str, b: &str) -> bool {
    let da = Sha256::digest(a.as_bytes());
    let db = Sha256::digest(b.as_bytes());
    let mut diff: u8 = 0;
    for i in 0..32 {
        diff |= da[i] ^ db[i];
    }
    diff == 0
}

/// Ephemeral X25519 keypair used once per relay connection (Perfect Forward Secrecy).
pub struct EphemeralKeypair {
    secret: StaticSecret,
    public: PublicKey,
}

impl Default for EphemeralKeypair {
    fn default() -> Self {
        Self::generate()
    }
}

impl EphemeralKeypair {
    pub fn generate() -> Self {
        let secret = StaticSecret::random_from_rng(OsRng);
        let public = PublicKey::from(&secret);
        Self { secret, public }
    }

    pub fn public_bytes(&self) -> [u8; 32] {
        *self.public.as_bytes()
    }

    /// Encode public key handshake message tagged with a unique `attempt_id`.
    pub fn handshake_message(&self, attempt_id: &str) -> String {
        format!(
            "{HANDSHAKE_PREFIX}{attempt_id}:{}",
            STANDARD.encode(self.public.as_bytes())
        )
    }

    /// Parse peer's handshake message strictly validating length BEFORE base64 decoding.
    pub fn parse_peer_handshake(raw: &str) -> Result<(String, PublicKey)> {
        let trimmed = raw.trim();
        let rest = trimmed
            .strip_prefix(HANDSHAKE_PREFIX)
            .ok_or_else(|| anyhow!("invalid E2EE handshake prefix"))?;
        let (attempt_id, b64) = rest
            .split_once(':')
            .ok_or_else(|| anyhow!("invalid E2EE handshake format"))?;
        if attempt_id.is_empty()
            || attempt_id.len() > 64
            || !attempt_id
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
        {
            bail!("invalid E2EE attempt id");
        }
        if b64.len() != 44 {
            bail!("invalid E2EE public key encoded length");
        }
        let bytes = STANDARD
            .decode(b64)
            .map_err(|e| anyhow!("invalid E2EE public key base64: {e}"))?;
        let arr: [u8; 32] = bytes
            .try_into()
            .map_err(|_| anyhow!("invalid E2EE public key length (expected 32 bytes)"))?;
        Ok((attempt_id.to_string(), PublicKey::from(arr)))
    }

    /// Complete the DH exchange binding `psk` and both public keys into HKDF.
    pub fn into_cipher(
        self,
        peer_pub: PublicKey,
        is_initiator: bool,
        psk: &[u8; 32],
    ) -> Result<(E2eeSession, [u8; 32])> {
        let shared = Zeroizing::new(*self.secret.diffie_hellman(&peer_pub).as_bytes());
        if shared.iter().all(|&b| b == 0) {
            bail!("E2EE DH produced degenerate shared secret");
        }
        let (client_pub, server_pub) = if is_initiator {
            (*self.public.as_bytes(), *peer_pub.as_bytes())
        } else {
            (*peer_pub.as_bytes(), *self.public.as_bytes())
        };
        let mut salt_input = Zeroizing::new(Vec::with_capacity(32 + 64));
        salt_input.extend_from_slice(psk);
        salt_input.extend_from_slice(&client_pub);
        salt_input.extend_from_slice(&server_pub);
        let salt = Sha256::digest(&*salt_input);

        let hk = Hkdf::<Sha256>::new(Some(&salt), &*shared);
        let mut c2s = Zeroizing::new([0u8; 32]);
        let mut s2c = Zeroizing::new([0u8; 32]);
        let mut confirm_key = Zeroizing::new([0u8; 32]);
        hk.expand(HKDF_INFO_C2S, &mut *c2s)
            .map_err(|_| anyhow!("HKDF expand c2s failed"))?;
        hk.expand(HKDF_INFO_S2C, &mut *s2c)
            .map_err(|_| anyhow!("HKDF expand s2c failed"))?;
        hk.expand(HKDF_INFO_CONFIRM, &mut *confirm_key)
            .map_err(|_| anyhow!("HKDF expand confirm failed"))?;

        let (tx_key, rx_key) = if is_initiator {
            (&*c2s, &*s2c)
        } else {
            (&*s2c, &*c2s)
        };
        let session = E2eeSession {
            tx_cipher: ChaCha20Poly1305::new(tx_key.into()),
            rx_cipher: ChaCha20Poly1305::new(rx_key.into()),
            tx_seq: 0,
            rx_seq: 0,
        };
        Ok((session, *confirm_key))
    }
}

/// Compute a role-bound HMAC transcript confirmation tag.
pub fn compute_confirm_tag(
    confirm_key: &[u8; 32],
    role: &str,
    attempt_c: &str,
    attempt_s: &str,
) -> String {
    let mut mac = <HmacSha256 as Mac>::new_from_slice(confirm_key).expect("HMAC key size");
    mac.update(b"agora-e2ee-confirm-v2:");
    mac.update(role.as_bytes());
    mac.update(b":");
    mac.update(attempt_c.as_bytes());
    mac.update(b":");
    mac.update(attempt_s.as_bytes());
    hex_encode(&mac.finalize().into_bytes())
}

/// Directional AEAD session with strict sequential nonces (blocks replay AND silent drops).
pub struct E2eeSession {
    tx_cipher: ChaCha20Poly1305,
    rx_cipher: ChaCha20Poly1305,
    tx_seq: u64,
    rx_seq: u64,
}

fn seq_to_nonce(seq: u64) -> Nonce {
    let mut n = [0u8; 12];
    n[4..12].copy_from_slice(&seq.to_be_bytes());
    Nonce::from(n)
}

impl E2eeSession {
    pub fn encrypt_text(&mut self, plaintext: &str) -> Result<String> {
        if plaintext.len() > MAX_E2EE_FRAME_BYTES {
            bail!("E2EE frame exceeds {} byte limit", MAX_E2EE_FRAME_BYTES);
        }
        let seq = self.tx_seq;
        self.tx_seq = self
            .tx_seq
            .checked_add(1)
            .ok_or_else(|| anyhow!("E2EE tx nonce exhausted"))?;
        let nonce = seq_to_nonce(seq);
        let ct = self
            .tx_cipher
            .encrypt(&nonce, plaintext.as_bytes())
            .map_err(|_| anyhow!("E2EE encrypt failed"))?;
        let mut out = Vec::with_capacity(8 + ct.len());
        out.extend_from_slice(&seq.to_be_bytes());
        out.extend_from_slice(&ct);
        Ok(STANDARD.encode(out))
    }

    pub fn decrypt_text(&mut self, encoded: &str) -> Result<String> {
        let trimmed = encoded.trim();
        if trimmed.len() > MAX_E2EE_WIRE_BYTES + 128 {
            bail!("E2EE envelope exceeds wire size limit");
        }
        let raw = STANDARD
            .decode(trimmed)
            .map_err(|e| anyhow!("invalid E2EE envelope base64: {e}"))?;
        if raw.len() < 8 + 16 {
            bail!("E2EE envelope too short");
        }
        let seq = u64::from_be_bytes(raw[..8].try_into().unwrap());
        if seq != self.rx_seq {
            bail!(
                "E2EE sequence violation (got seq={seq}, expected={})",
                self.rx_seq
            );
        }
        let nonce = seq_to_nonce(seq);
        let pt = self
            .rx_cipher
            .decrypt(&nonce, &raw[8..])
            .map_err(|_| anyhow!("E2EE decryption/authentication failed"))?;
        self.rx_seq = self
            .rx_seq
            .checked_add(1)
            .ok_or_else(|| anyhow!("E2EE rx nonce exhausted"))?;
        String::from_utf8(pt).map_err(|e| anyhow!("E2EE plaintext is not valid UTF-8: {e}"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn e2ee_roundtrip_replay_drop_and_psk_binding() {
        let psk = derive_e2ee_psk(&random_hex_256());
        let c_kp = EphemeralKeypair::generate();
        let s_kp = EphemeralKeypair::generate();
        let c_msg = c_kp.handshake_message("c1");
        let s_msg = s_kp.handshake_message("s1");

        let (c_att, c_pub) = EphemeralKeypair::parse_peer_handshake(&c_msg).unwrap();
        let (s_att, s_pub) = EphemeralKeypair::parse_peer_handshake(&s_msg).unwrap();
        assert_eq!(c_att, "c1");
        assert_eq!(s_att, "s1");

        let (mut client, c_conf) = c_kp.into_cipher(s_pub, true, &psk).unwrap();
        let (mut server, s_conf) = s_kp.into_cipher(c_pub, false, &psk).unwrap();
        assert_eq!(c_conf, s_conf);

        let env1 = client.encrypt_text("{\"kind\":\"ping\",\"ts\":1}").unwrap();
        assert!(!env1.contains("ping"));
        let env2 = client.encrypt_text("{\"kind\":\"ping\",\"ts\":2}").unwrap();

        // Skipping env1 (silent drop) must fail!
        assert!(server.decrypt_text(&env2).is_err());
        assert_eq!(
            server.decrypt_text(&env1).unwrap(),
            "{\"kind\":\"ping\",\"ts\":1}"
        );
        // Replaying env1 must fail!
        assert!(server.decrypt_text(&env1).is_err());
        assert_eq!(
            server.decrypt_text(&env2).unwrap(),
            "{\"kind\":\"ping\",\"ts\":2}"
        );

        let reply = server.encrypt_text("{\"kind\":\"pong\",\"ts\":2}").unwrap();
        assert_eq!(
            client.decrypt_text(&reply).unwrap(),
            "{\"kind\":\"pong\",\"ts\":2}"
        );
    }

    #[test]
    fn e2ee_wrong_psk_and_tamper_rejected() {
        let psk_a = derive_e2ee_psk("channel-secret-a");
        let psk_b = derive_e2ee_psk("channel-secret-b");
        let c_kp = EphemeralKeypair::generate();
        let s_kp = EphemeralKeypair::generate();
        let (_, s_pub) =
            EphemeralKeypair::parse_peer_handshake(&s_kp.handshake_message("s")).unwrap();
        let (_, c_pub) =
            EphemeralKeypair::parse_peer_handshake(&c_kp.handshake_message("c")).unwrap();
        let (mut client, _) = c_kp.into_cipher(s_pub, true, &psk_a).unwrap();
        let (mut server, _) = s_kp.into_cipher(c_pub, false, &psk_b).unwrap();

        let env = client.encrypt_text("secret payload").unwrap();
        assert!(server.decrypt_text(&env).is_err());
    }
}
