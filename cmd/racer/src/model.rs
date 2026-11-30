//! Object protocol values plus application-owned page encryption descriptors.

use crate::error::{Error, Result};
use racer_wire::control::KeyId;
pub use racer_wire::object::model::*;

/// Authentication tag size in the application's page encryption format.
pub const AEAD_TAG_BYTES: u32 = 16;

/// Application configuration constructor, distinct from wire syntax errors.
pub fn key_id_from_generation(generation: u64, suffix: u32) -> Result<KeyId> {
    KeyId::from_generation(generation, suffix).map_err(|_| Error::InvalidConfiguration)
}

/// Application-owned 192-bit extended nonce.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Nonce(pub [u8; 24]);

/// Page cipher identifiers shared by AAD, disk records, and signed peer headers.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[repr(u32)]
pub enum PageCipher {
    /// C2SP XAES-256-GCM with a 192-bit nonce and a 128-bit tag.
    Xaes256Gcm = 1,

    /// Unencrypted body under the XAES-256-GCM tag it would carry as ciphertext.
    Xaes256GcmTagOnly = 2,
}

impl TryFrom<u32> for PageCipher {
    type Error = Error;

    fn try_from(value: u32) -> Result<Self> {
        match value {
            1 => Ok(Self::Xaes256Gcm),
            2 => Ok(Self::Xaes256GcmTagOnly),
            _ => Err(Error::CorruptRecord),
        }
    }
}

/// Immutable encryption descriptor shared by memory, peers, and storage.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct PageEnvelope {
    pub cipher: PageCipher,

    /// Cluster page size the page was cut at; bounds `plaintext_length`.
    pub page_size: PageSize,

    pub page: PageId,

    pub key_id: KeyId,

    pub nonce: Nonce,

    pub plaintext_length: u32,

    /// Includes the AEAD tag, excludes disk alignment padding and record headers.
    pub ciphertext_length: u32,
}

impl PageEnvelope {
    /// Check structural bounds, not identity, final-page length, or authentication.
    pub fn validate(&self) -> Result<()> {
        if self.plaintext_length == 0
            || u64::from(self.plaintext_length) > self.page_size.get()
            || self.plaintext_length.checked_add(AEAD_TAG_BYTES) != Some(self.ciphertext_length)
        {
            return Err(Error::CorruptRecord);
        }
        Ok(())
    }
}

impl PageDescriptor for PageEnvelope {
    fn validate_structure(&self) -> racer_wire::object::Result<()> {
        self.validate()
            .map_err(|_| racer_wire::object::Error::CorruptRecord)
    }

    fn page(&self) -> &PageId {
        &self.page
    }

    fn plaintext_length(&self) -> u32 {
        self.plaintext_length
    }

    fn page_size(&self) -> PageSize {
        self.page_size
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use racer_wire::control::CacheId;

    fn descriptor(etag: &str, length: u64) -> VersionMetadata {
        VersionMetadata {
            content_type: None,
            version: ObjectVersion {
                object: ObjectId {
                    cache: CacheId("cache".into()),
                    key: CacheKey([0; 32]),
                },
                etag: StrongEtag::test_value(etag),
            },
            length,
        }
    }

    #[test]
    fn cipher_id_accepts_only_known_values() {
        assert_eq!(PageCipher::try_from(1), Ok(PageCipher::Xaes256Gcm));
        assert_eq!(PageCipher::try_from(2), Ok(PageCipher::Xaes256GcmTagOnly));
        for value in [0, 3, u32::MAX] {
            assert_eq!(PageCipher::try_from(value), Err(Error::CorruptRecord));
        }
    }

    #[test]
    fn page_bounds_follow_the_declared_page_size() {
        let small = PageSize::new(64 << 10).unwrap();
        let descriptor = descriptor("v1", 3 * small.get() + 5);
        let mut envelope = PageEnvelope {
            page_size: small,
            cipher: PageCipher::Xaes256Gcm,
            page: PageId {
                version: descriptor.version.clone(),
                number: PageNumber(3),
            },
            key_id: KeyId([0; 16]),
            nonce: Nonce([0; 24]),
            plaintext_length: 5,
            ciphertext_length: 21,
        };
        let corrupt = Err(racer_wire::object::Error::CorruptRecord);
        assert_eq!(descriptor.validate_page(&envelope), Ok(()));
        assert_eq!(descriptor.validate_page_in(&envelope, small), Ok(()));
        // The cluster's size is another: the page was cut at other offsets.
        assert_eq!(
            descriptor.validate_page_in(&envelope, PageSize::DEFAULT),
            corrupt
        );
        envelope.page.number = PageNumber(1);
        envelope.plaintext_length = small.get() as u32;
        envelope.ciphertext_length = envelope.plaintext_length + 16;
        assert_eq!(descriptor.validate_page(&envelope), Ok(()));
        // A small page never carries more than its declared size.
        envelope.plaintext_length += 1;
        envelope.ciphertext_length += 1;
        assert_eq!(envelope.validate(), Err(Error::CorruptRecord));
    }

    #[test]
    fn page_bounds_use_total_version_length_and_reject_empty_overflow_and_mismatch() {
        let descriptor = descriptor("v1", PAGE_BYTES + 3);
        let mut envelope = PageEnvelope {
            page_size: racer_wire::object::PageSize::DEFAULT,
            cipher: PageCipher::Xaes256Gcm,
            page: PageId {
                version: descriptor.version.clone(),
                number: PageNumber(1),
            },
            key_id: KeyId([0; 16]),
            nonce: Nonce([0; 24]),
            plaintext_length: 3,
            ciphertext_length: 19,
        };
        let corrupt = Err(racer_wire::object::Error::CorruptRecord);
        assert_eq!(descriptor.validate_page(&envelope), Ok(()));
        envelope.ciphertext_length = 18;
        assert_eq!(descriptor.validate_page(&envelope), corrupt);
        envelope.ciphertext_length = 19;
        envelope.plaintext_length = 4;
        assert_eq!(descriptor.validate_page(&envelope), corrupt);
        envelope.plaintext_length = 3;
        for number in [2, u64::MAX] {
            envelope.page.number = PageNumber(number);
            assert_eq!(descriptor.validate_page(&envelope), corrupt);
        }
        envelope.page.number = PageNumber(0);
        let empty = VersionMetadata {
            length: 0,
            ..descriptor.clone()
        };
        assert_eq!(empty.validate_page(&envelope), corrupt);
        envelope.page.version.etag = StrongEtag::test_value("other");
        assert_eq!(descriptor.validate_page(&envelope), corrupt);
    }

    #[test]
    fn envelope_enforces_nonempty_bounded_plaintext_and_exact_tag_length() {
        let mut envelope = PageEnvelope {
            page_size: racer_wire::object::PageSize::DEFAULT,
            cipher: PageCipher::Xaes256Gcm,
            page: PageId {
                version: ObjectVersion {
                    object: ObjectId {
                        cache: CacheId("cache".into()),
                        key: CacheKey([0; 32]),
                    },
                    etag: StrongEtag::parse(b"\"v1\"").unwrap(),
                },
                number: PageNumber(0),
            },
            key_id: KeyId([0; 16]),
            nonce: Nonce([0; 24]),
            plaintext_length: 1,
            ciphertext_length: 17,
        };
        for length in [1, PAGE_BYTES as u32] {
            envelope.plaintext_length = length;
            envelope.ciphertext_length = length + AEAD_TAG_BYTES;
            assert_eq!(envelope.validate(), Ok(()));
            envelope.ciphertext_length += 1;
            assert_eq!(envelope.validate(), Err(Error::CorruptRecord));
        }
        for (plaintext, ciphertext) in [
            (0, 16),
            (PAGE_BYTES as u32 + 1, PAGE_BYTES as u32 + 17),
            (u32::MAX, 15),
        ] {
            envelope.plaintext_length = plaintext;
            envelope.ciphertext_length = ciphertext;
            assert_eq!(envelope.validate(), Err(Error::CorruptRecord));
        }
    }
}
