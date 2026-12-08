use racer_object_wire::CacheId;
use racer_object_wire::http::StartLine;
use racer_object_wire::object::client;
use racer_object_wire::object::{
    ByteRange, CacheKey, Error, ExpiresAt, MAX_WIRE_INTEGER, ObjectId, ObjectMetadata,
    ObjectVersion, PAGE_BYTES, StrongEtag, parse_decimal,
};

fn metadata(length: u64) -> ObjectMetadata {
    ObjectMetadata {
        content_type: None,
        version: ObjectVersion {
            object: ObjectId {
                cache: CacheId("cache".into()),
                key: CacheKey([0; 32]),
            },
            etag: StrongEtag::parse(b"\"v1\"").unwrap(),
        },
        length,
        expires_at: ExpiresAt::from_unix_millis(0).unwrap(),
    }
}

#[test]
fn full_get_of_the_largest_object_has_its_exact_length() {
    let metadata = metadata(MAX_WIRE_INTEGER);
    assert_eq!(metadata.validate(), Ok(()));
    let range = ByteRange::from(0)
        .unwrap()
        .resolve(metadata.length)
        .unwrap();
    let head = client::get_head(&metadata, Some(range), false).unwrap();
    assert!(matches!(head.start, StartLine::Response { status: 200 }));
    assert_eq!(
        parse_decimal(head.unique("Content-Length").unwrap().unwrap()),
        Ok(MAX_WIRE_INTEGER)
    );
    assert_eq!(head.unique("Content-Range").unwrap(), None);
}

#[test]
fn ranged_get_at_the_maximum_offset_reports_its_content_range() {
    let metadata = metadata(MAX_WIRE_INTEGER);
    let range = ByteRange::from(MAX_WIRE_INTEGER - 1)
        .unwrap()
        .resolve(metadata.length)
        .unwrap();
    let head = client::get_head(&metadata, Some(range), true).unwrap();
    assert!(matches!(head.start, StartLine::Response { status: 206 }));
    assert_eq!(
        head.unique("Content-Length").unwrap(),
        Some(b"1".as_slice())
    );
    assert_eq!(
        head.unique("Content-Range").unwrap(),
        Some(format!("bytes {0}-{0}/{1}", MAX_WIRE_INTEGER - 1, MAX_WIRE_INTEGER).as_bytes())
    );
}

#[test]
fn get_heads_reject_inconsistent_ranges() {
    let metadata = metadata(PAGE_BYTES + 3);
    let tail = ByteRange::from(1)
        .unwrap()
        .resolve(metadata.length)
        .unwrap();
    // A whole-object response must cover the whole object.
    assert!(matches!(
        client::get_head(&metadata, Some(tail), false),
        Err(Error::BadGateway)
    ));
    // A nonempty object always has a range, and a partial response needs one.
    assert!(client::get_head(&metadata, None, false).is_err());
    assert!(client::get_head(&self::metadata(0), None, true).is_err());
}

#[test]
fn empty_get_has_an_empty_body() {
    let head = client::get_head(&metadata(0), None, false).unwrap();
    assert!(matches!(head.start, StartLine::Response { status: 200 }));
    assert_eq!(
        head.unique("Content-Length").unwrap(),
        Some(b"0".as_slice())
    );
}
