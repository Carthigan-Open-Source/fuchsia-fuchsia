// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! HCTR2 length-preserving encryption with AES-256 (<https://eprint.iacr.org/2021/1441>), as
//! used by fscrypt's `AES_256_HCTR2` filenames encryption mode.

use aes::cipher::{Block, BlockCipherDecrypt, BlockCipherEncrypt, KeyInit};
use anyhow::{Error, anyhow};
use polyval::Polyval;
use polyval::universal_hash::UniversalHash as _;

/// HCTR2 operates on 16-byte blocks; messages must contain at least one full block.
pub const BLOCK_SIZE: usize = 16;
/// fscrypt always uses a 32-byte tweak.
pub const TWEAK_SIZE: usize = 32;

/// Pre-expanded AES-256-HCTR2 cipher state.
pub struct Hctr2 {
    cipher: aes::Aes256,
    polyval: Polyval,
    l: [u8; BLOCK_SIZE],
}

impl std::fmt::Debug for Hctr2 {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Hctr2").finish_non_exhaustive()
    }
}

impl Hctr2 {
    /// Expands `key` into a reusable HCTR2 cipher instance.
    pub fn new(key: &[u8; 32]) -> Self {
        let cipher = aes::Aes256::new(key.into());
        let mut h = Block::<aes::Aes256>::default();
        cipher.encrypt_block(&mut h);
        let mut l: Block<aes::Aes256> = 1u128.to_le_bytes().into();
        cipher.encrypt_block(&mut l);
        let h_bytes: [u8; BLOCK_SIZE] = h.into();
        Self { cipher, polyval: Polyval::new(&h_bytes.into()), l: l.into() }
    }

    /// Encrypts `buf` in place.  `buf` must be at least [`BLOCK_SIZE`] bytes long.
    pub fn encrypt(&self, tweak: &[u8; TWEAK_SIZE], buf: &mut [u8]) -> Result<(), Error> {
        self.crypt(tweak, buf, true)
    }

    /// Decrypts `buf` in place.  `buf` must be at least [`BLOCK_SIZE`] bytes long.
    pub fn decrypt(&self, tweak: &[u8; TWEAK_SIZE], buf: &mut [u8]) -> Result<(), Error> {
        self.crypt(tweak, buf, false)
    }

    /// Absorbs the tweak-length block and `tweak` into a fresh `Polyval` state so both hash passes
    /// in [`Self::crypt`] can reuse the tweak prefix.
    fn hash_tweak(&self, tweak: &[u8; TWEAK_SIZE], has_remainder: bool) -> Polyval {
        let mut polyval = self.polyval.clone();
        let tweak_len_block = (TWEAK_SIZE as u128 * 8 * 2) + 2 + u128::from(has_remainder);
        polyval.update_padded(&tweak_len_block.to_le_bytes());
        polyval.update_padded(tweak);
        polyval
    }

    /// Finishes the tweak-and-tail hash H(T, N) from a `Polyval` state seeded by
    /// [`Self::hash_tweak`].
    fn finish_hash(mut polyval: Polyval, tail: &[u8]) -> u128 {
        let remainder = tail.len() % BLOCK_SIZE;
        if remainder != 0 {
            let full = tail.len() - remainder;
            polyval.update_padded(&tail[..full]);
            let mut block = [0u8; BLOCK_SIZE];
            block[..remainder].copy_from_slice(&tail[full..]);
            block[remainder] = 1;
            polyval.update_padded(&block);
        } else {
            polyval.update_padded(tail);
        }
        let tag: [u8; BLOCK_SIZE] = polyval.finalize().into();
        u128::from_le_bytes(tag)
    }

    /// XORs `data` with the XCTR keystream seeded by `seed`.
    fn xctr(&self, seed: &[u8; BLOCK_SIZE], data: &mut [u8]) {
        let seed = u128::from_le_bytes(*seed);
        for (i, chunk) in data.chunks_mut(BLOCK_SIZE).enumerate() {
            let mut block: Block<aes::Aes256> = (seed ^ (i as u128 + 1)).to_le_bytes().into();
            self.cipher.encrypt_block(&mut block);
            chunk.iter_mut().zip(block.iter()).for_each(|(d, k)| *d ^= k);
        }
    }

    fn xor_block(a: &[u8; BLOCK_SIZE], b: u128) -> [u8; BLOCK_SIZE] {
        (u128::from_le_bytes(*a) ^ b).to_le_bytes()
    }

    fn crypt(&self, tweak: &[u8; TWEAK_SIZE], buf: &mut [u8], encrypt: bool) -> Result<(), Error> {
        let (head, tail) = buf
            .split_first_chunk_mut::<BLOCK_SIZE>()
            .ok_or_else(|| anyhow!("HCTR2 requires at least {BLOCK_SIZE} bytes"))?;
        let tweak_hash = self.hash_tweak(tweak, tail.len() % BLOCK_SIZE != 0);
        // Encryption maps (M, N) -> (U, V); decryption runs the same steps in reverse.
        let (h1, tweak_hash) = if tail.is_empty() {
            (Self::finish_hash(tweak_hash, tail), None)
        } else {
            (Self::finish_hash(tweak_hash.clone(), tail), Some(tweak_hash))
        };
        let mm = Self::xor_block(head, h1);
        let mut block: Block<aes::Aes256> = mm.into();
        if encrypt {
            self.cipher.encrypt_block(&mut block);
        } else {
            self.cipher.decrypt_block(&mut block);
        }
        let uu: [u8; BLOCK_SIZE] = block.into();
        let h2 = if let Some(tweak_hash) = tweak_hash {
            let seed = Self::xor_block(&mm, u128::from_le_bytes(uu) ^ u128::from_le_bytes(self.l));
            self.xctr(&seed, tail);
            Self::finish_hash(tweak_hash, tail)
        } else {
            h1
        };
        *head = Self::xor_block(&uu, h2);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_polyval_rfc8452() {
        // RFC 8452, Appendix A.
        let h: [u8; BLOCK_SIZE] =
            hex::decode("25629347589242761d31f826ba4b757b").unwrap().try_into().unwrap();
        let mut polyval = Polyval::new(&h.into());
        polyval.update_padded(
            &hex::decode("4f4f95668c83dfb6401762bb2d01a262d1a24ddd2721d006bbe45f20d3c9f362")
                .unwrap(),
        );
        let tag: [u8; BLOCK_SIZE] = polyval.finalize().into();
        assert_eq!(hex::encode(tag), "f7a3b47b846119fae5b7866cf5e5b77e");
    }

    /// AES-256 vectors from Linux crypto/testmgr.h (`aes_hctr2_tv_template`).
    const VECTORS: &[(&str, &str, &str, &str)] = &[
        // (key, tweak, plaintext, ciphertext)
        (
            "9eebb2493c1cf5f46a99c2c4dfb1f4dd752057ea2c4fcdb2a53d7b491eabfd0f",
            "df63d4abd249f3d8338137607dfa7308d8496d80e82f6254eb0ea9395b457f8a",
            "67c9f23084418e43fbf3b33e79367fe8",
            "2738784716d971352e7edd7e433cb840",
        ),
        (
            "93fa7ee20e67c439e7ca4795689d5e5a7c2619abc6ca6a4c45a69642ae6cffe7",
            "ea8247953b22a13a6aca244c507e23cd0e50e541b66529d8302300d254a7d656",
            "db1f1fecad836e5d19a5f63bb4935a576f",
            "f1466e9db301f06bc2ac5788486d407268",
        ),
        (
            "362b5797f85dcd995f1a5a441d920f27cc16d72b856399d3ba96a1dbd26068da",
            "ef5869b12c5e9a4724c1b169e112938f433d6d00db5ed8d9129afed9ff2daac4",
            "5ea8681985981223260accdb0a04b9df4db3487bb0e3c819435a4606942df2",
            "dbfdc803d0ecc1febd6437b88243624e7e54a3e224a727e8a4d5b36cb226b4",
        ),
        (
            "0365036e4de6e84e8bbe22194831eed9a09121be6289de78d9b036a33cce43d5",
            "a9c34be70ffc6dbf5627211cfcd604105f43e23035296c1090f1bf61ed0f8a91",
            concat!(
                "07aa0226b498115e3341215151632c7200ab32a71cc83c9c250e8b9adf85ed2df4f2bc55ca926d22",
                "fd223b424c0b74ec",
            ),
            concat!(
                "7bb1436dd8726cf6676a00c4f1f0f5a4fc6091ab460b15fcd7c12815a1fcf7688ecc276200645672",
                "a617d73f67801058",
            ),
        ),
        (
            "a52824341a3cd8f705918fee851f357f803dfc9b94f6fc9e190900a904314f11",
            "a1ba4995ff346db8cd875d5efdea85db8a7b5eb25d57dd62aca98c41429475b7",
            concat!(
                "69b4e88c37e86782f1ec5d04e5149113dff2871b69811d71709e9c3bde497011a0a3db0d544f6669",
                "d7db80a7709268ce81042cc6abaee56015e96fefaa8fa7a7638ff2f077f1a8eae1b71f9eab9e4b3f",
                "07875b6fcda8afb9fa700b52b8a8a79e075fa60eb39b791379c33e8d1c2c68c8511d3c7b7d79772a",
                "5665c5542328b003",
            ),
            concat!(
                "ebf998863c409f168401f9060feb3ca94ca48e5dc38de5d3aea6e6ccd62d374f99c8a32146b869f2",
                "e31489d7b9f59e4e07936f788e6bea8ffb43b83e9b4c1d7e209ac587eeaff6f946c5188ae869e796",
                "52555f001e1adccc13a5eeff4b27cadc10a64876984394a3c7e2c9659b0814261d68fb150a334984",
                "84335a1b24463192",
            ),
        ),
        (
            "364511a2985f967cc6b494310a6709326c6f6f00f017cbaca5a9479e2e852ffa",
            "2888aa9b593b1e9782e55c9e6d1411196e388fd5402bcaf97b4ce4a3d0d28a13",
            concat!(
                "95d2f7711bcaa586d94801932f7955297113150ee612bc4d8a31e3402ac65e0d68bb4a628dc74577",
                "d2b8c71df1d25d97cfac52e53277b6da3085cf2b98e9aa3462b5239eb7a6d4e0b458188c4dde4d01",
                "838924cafb11d482307a8135a0b4d4b684ea47918c198625a6068d78e6ed87ebdaea737cbf66b872",
                "e30ab80ccb1a73f1a7ca0ade572bbd2beb8b243822d30e1f17a084983177fd346a4e3d844c0efbed",
                "c82a51fad873218adbb5fe1feec4e8655484dd966dfdd3317736526b804f9eb4a255bf6641494e87",
                "a70ccae7a5c5f66f2756e24822dd5f593cf19f83e52dfb71add1ae1b205c47b73bd314ce8142b10a",
                "f049fac2e786bfcdb0959f8f794154",
            ),
            concat!(
                "f65751c425612dfad6d93f9a8151dd8e3de7aa2db1dac8a69daa3cab62f280c32ce758721d44c528",
                "7fb4f9bc9cb2ab8efad14d72d979f5a0243e90253114384559c8f6e2c6f6c1a7b2f8a7a92b6f123a",
                "b081a4085759b1564c8f1855335fd66ac6a04bd66b643e9efd6616e2dbeb5fb350503ede8d727601",
                "beccc952092d8de7d6c366db3608d177c87346262429bf682d2a99435655e493afae4de7554ac045",
                "26eb3b12907cdcd1d56f0ad0a9d74b890b07d886ada1c4691f5e8bc49e914125569869783a9eae91",
                "d8d9fafbff812509fced2d87bc04629735e126c2461ccfd714ed0209a5b2b6aa274e61b3716b4716",
                "b7e8d4af52eb6a6bdb4c65219e1c36",
            ),
        ),
        (
            "d381721823ff6f4a2574290d518a0e13c1535d308dee750d14d669c915a90c60",
            "659bd4a87d291df4c4d69b6a28ab64e2628197c581aaf944c1725982af16c82c",
            concat!(
                "c76b526a10f0cc09c1121d6d21a678f505a3696091369857ba0c14ccf32d7303c6b25fc81627375d",
                "d00b87b250947b5804f4e07f6e578ec94184c1b17e4b91123a8b5d50827bcbd99ad94e1806239ed4",
                "a52098efb5dae5c08a6a837715841eae78949ddfb7d1ea67aab01415fa672184d3412aceba4b4ae8",
                "9562a955f080adbdabafdd4fa57c1336ed5e4f72ad4bf1d0884eec2c88105eea12c0160129a3a055",
                "aa68f3e99d3b0d3b6decf8a02df0908d1ce288d42471f9b3c19fc5d67670c52e9cacdb90bd8372ba",
                "6eb5a55383a9a5bf7d060e3c2ad204b51e19380916d2821f751856b8960ba6f9cf62d9325da9d71d",
                "ece4df1bbef136eee37bb52feef8533d6ab770a9fc9c5725f28910d3b8a88c30ae234f0e13664fe1",
                "b6c0e4f8ef93bd6e15856be360811d68d731878909abd5961df36d6780ca07315da7e4fb3ef29b33",
                "5218c830fe2dca1e79927a605cb65887a436a267928ba4b7f186dfdcc07e8f63d2a2dc78eb4fd896",
                "47cab891f9f794215f9a9f5bb840414b66696a72d0cb70b793b5379605374fe58ca75a4e8bb784ea",
                "c7fc196e1f5aa1ac187d523bb3346299e49e31043fc08d84177c25485267112767bb5a85ca56b25c",
                "e6ecd5963d15fcfb2225f413e5934b9a77f15218fa165e490345a808fab34192795033cad0d74255",
                "c39a0c4ed9a43c86809f53d1a42ed1bcf1546e93a465998edf29c0646307bbea",
            ),
            concat!(
                "9f7287c717fb201565b355a81c8e5232b1828dbfb59f100ae80c7062ef89b61f73cce4cc7a3a754a",
                "26e7f5d77b17392dd2276ef92f9ee2f6fa16c2f24926a75be7ca250e45a034c29a37797e7c581894",
                "10a87c48a9d763899e614d2634d9f0b12d172c6f7c350ebe77717c175bab70db2f540fa9c8f4f5ab",
                "52043ab803a7fd57455ebc77e1ee798c587b1ff775de681798858a185cd239787a6f266ee11391dd",
                "df0e6e67cc5153d8175ecea7e4affaf34f9f019b04e7fcf96adc1d0c9aaa3a7a7303dfbf3b82beb0",
                "b4a4cf07d7de7125c510ee0a15968b4ffeb828bd4acdeb9f5d00c1eee81644ece97bd6851729cf58",
                "20abf7ce6be7717d4fa8b0e97d70d60b2e20b11a6337aa2c94eed5f6582af47a4cbaf5e93c6f9513",
                "5f96815bb562f2d78dbea13151e6fec9077d0f003a668c4b94aae556decd74a748676fedc96aefaf",
                "9ab7ae60fac03739a525e522ea8255683e30c35ab629737ab6fb34ee517c54e5014d7225324aa368",
                "809a89c511664c8c4450bed7a0eea6bb920ce6d78351b1696340f3f49284c43829fbb484a0197516",
                "60bf0a9c89eeadb443f97139457c248330bbee28b0867bec93c1bfb9971b96efee5835611219da25",
                "77e5801a31279be4da8b7e514dcb01194fdc921a17d56bf450e306e4769f6500bd7ae26426f2e47e",
                "40f280ab62d5ef238bfb6f246e9b660ef41c241e1d269509943cb2b602a7d99a",
            ),
        ),
    ];

    #[test]
    fn test_hctr2_vectors() {
        for (i, (key, tweak, ptext, ctext)) in VECTORS.iter().enumerate() {
            let key: [u8; 32] = hex::decode(key).unwrap().try_into().unwrap();
            let tweak: [u8; 32] = hex::decode(tweak).unwrap().try_into().unwrap();
            let ptext = hex::decode(ptext).unwrap();
            let ctext = hex::decode(ctext).unwrap();
            let hctr2 = Hctr2::new(&key);
            let mut buf = ptext.clone();
            hctr2.encrypt(&tweak, &mut buf).unwrap();
            assert_eq!(buf, ctext, "vector {i} encrypt");
            hctr2.decrypt(&tweak, &mut buf).unwrap();
            assert_eq!(buf, ptext, "vector {i} decrypt");
        }
    }

    #[test]
    fn test_hctr2_rejects_short_input() {
        let hctr2 = Hctr2::new(&[0; 32]);
        let mut buf = [0; BLOCK_SIZE - 1];
        assert!(hctr2.encrypt(&[0; TWEAK_SIZE], &mut buf).is_err());
        assert!(hctr2.decrypt(&[0; TWEAK_SIZE], &mut buf).is_err());
    }
}
