//! A task release is signed once by its publisher, not once per customer.
//! No URL, account data, or key supplied by dispatch is a trust anchor.
use crate::protocol::{GpuCompute, TaskAssignMessage};
use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine};
use ring::signature::{UnparsedPublicKey, ED25519};
use sha2::{Digest, Sha256};

// Raw Ed25519 publisher keys. Keep in sync with dispatch task-keys.ts.
const TRUSTED_KEYS: &[[u8; 32]] = &[[
    0xb2, 0x83, 0x82, 0x2b, 0x58, 0xd3, 0x5f, 0x6c, 0x7e, 0xe9, 0x4d, 0xbf, 0xbf, 0xa1, 0x7e, 0xa5,
    0xff, 0xdf, 0x68, 0x38, 0x8d, 0xfa, 0xf7, 0x7f, 0x90, 0xb7, 0xea, 0x97, 0xd3, 0xc2, 0x44, 0x48,
]];

fn statement(task: &TaskAssignMessage, os: &str, arch: &str, gpu: GpuCompute) -> String {
    let compute = match gpu {
        GpuCompute::Mps => "mps",
        GpuCompute::Cuda => "cuda",
        GpuCompute::None => "none",
    };
    let mut message = format!(
        "decent-task-v1\n{}\nlight\n{os}/{arch}\n{compute}\n{}\n{}",
        task.task,
        task.payload.sha256,
        task.weights.len()
    );
    for weight in &task.weights {
        message.push('\n');
        message.push_str(&weight.sha256);
    }
    message
}

fn key_id(key: &[u8]) -> String {
    let [a, b, c, d, ..] = Sha256::digest(key)[..] else {
        unreachable!()
    };
    format!("{a:02x}{b:02x}{c:02x}{d:02x}")
}

fn matches_key(task: &TaskAssignMessage, message: &str, key: &[u8]) -> bool {
    let Some(proof) = &task.payload_signature else {
        return false;
    };
    proof.key_id == key_id(key)
        && URL_SAFE_NO_PAD.decode(&proof.sig).is_ok_and(|sig| {
            UnparsedPublicKey::new(&ED25519, key)
                .verify(message.as_bytes(), &sig)
                .is_ok()
        })
}

/// Private construction: the runner can only consume a verified assignment.
pub(crate) struct VerifiedTask(Box<TaskAssignMessage>);

impl VerifiedTask {
    pub(crate) fn verify(
        task: Box<TaskAssignMessage>,
        gpu: GpuCompute,
    ) -> Result<Self, Box<TaskAssignMessage>> {
        let message = statement(&task, std::env::consts::OS, std::env::consts::ARCH, gpu);
        let trusted = TRUSTED_KEYS
            .iter()
            .any(|key| matches_key(&task, &message, key));
        #[cfg(test)]
        let trusted = trusted || matches_key(&task, &message, fixtures::public_key());
        if trusted {
            Ok(Self(task))
        } else {
            Err(task)
        }
    }

    pub(crate) fn assignment(&self) -> &TaskAssignMessage {
        &self.0
    }
}

#[cfg(test)]
pub(crate) mod fixtures {
    use super::*;
    use crate::protocol::PayloadSignature;
    use ring::signature::{Ed25519KeyPair, KeyPair};
    use std::sync::OnceLock;

    fn signer() -> &'static Ed25519KeyPair {
        static PAIR: OnceLock<Ed25519KeyPair> = OnceLock::new();
        PAIR.get_or_init(|| {
            let doc = Ed25519KeyPair::generate_pkcs8(&ring::rand::SystemRandom::new()).unwrap();
            Ed25519KeyPair::from_pkcs8(doc.as_ref()).unwrap()
        })
    }

    pub(super) fn public_key() -> &'static [u8] {
        signer().public_key().as_ref()
    }

    pub(crate) fn sign(mut task: TaskAssignMessage) -> TaskAssignMessage {
        let message = statement(
            &task,
            std::env::consts::OS,
            std::env::consts::ARCH,
            GpuCompute::Mps,
        );
        task.payload_signature = Some(PayloadSignature {
            key_id: key_id(public_key()),
            sig: URL_SAFE_NO_PAD.encode(signer().sign(message.as_bytes()).as_ref()),
        });
        task
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::Value;

    fn wire() -> TaskAssignMessage {
        let cases: Value =
            serde_json::from_str(include_str!("../../../packages/protocol/fixtures/v2.json"))
                .unwrap();
        let signed = cases["cases"]
            .as_array()
            .unwrap()
            .iter()
            .find(|case| case["name"] == "taskAssign signed ordered weights")
            .unwrap();
        serde_json::from_value(signed["wire"].clone()).unwrap()
    }

    #[test]
    fn publisher_vector_matches_but_is_not_a_trust_anchor() {
        let v: Value = serde_json::from_str(include_str!(
            "../../../packages/protocol/fixtures/task-signature-v1.json"
        ))
        .unwrap();
        let (pairs, remainder) = v["publicKey"].as_str().unwrap().as_bytes().as_chunks::<2>();
        assert!(remainder.is_empty());
        assert_eq!(pairs.len(), 32);
        let key: Vec<_> = pairs
            .iter()
            .map(|b| u8::from_str_radix(std::str::from_utf8(b).unwrap(), 16).unwrap())
            .collect();
        let task = wire();
        let message = statement(&task, "macos", "aarch64", GpuCompute::Mps);
        assert_eq!(message, v["statement"]);
        assert!(matches_key(&task, &message, &key));
        for (os, arch, gpu) in [
            ("linux", "aarch64", GpuCompute::Mps),
            ("macos", "x86_64", GpuCompute::Mps),
            ("macos", "aarch64", GpuCompute::Cuda),
        ] {
            assert!(!matches_key(&task, &statement(&task, os, arch, gpu), &key));
        }
        assert!(VerifiedTask::verify(Box::new(task), GpuCompute::Mps).is_err());
    }

    #[test]
    fn release_identity_and_order_are_bound_but_expiring_links_are_not() {
        let original = fixtures::sign(wire());
        let accepts = |task| VerifiedTask::verify(Box::new(task), GpuCompute::Mps).is_ok();
        let mut renewed = original.clone();
        renewed.weights[0].get_url = "https://example.test/renewed".into();
        renewed.payload.get_url = "https://example.test/new".into();
        assert!(accepts(renewed));
        let mutations: &[fn(&mut TaskAssignMessage)] = &[
            |a| a.task.push('2'),
            |a| a.payload.sha256 = "f".repeat(64),
            |a| a.weights.swap(0, 1),
            |a| {
                a.weights.pop();
            },
            |a| a.weights[0].sha256 = "d".repeat(64),
            |a| a.payload_signature = None,
            |a| a.payload_signature.as_mut().unwrap().key_id = "unknown".into(),
            |a| a.payload_signature.as_mut().unwrap().sig = "A".repeat(86),
        ];
        for alter in mutations {
            let mut task = original.clone();
            alter(&mut task);
            assert!(!accepts(task));
        }
    }
}
