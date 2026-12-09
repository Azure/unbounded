//! `POST /v1/gpu-copies` request parsing and response heads.

use racer_object_wire::http::{Header, MessageHead, StartLine};
use racer_object_wire::object::Error;
use racer_object_wire::object::gpu_copy::{
    self, CopyState, GPU_COPY_PATH, GpuCopyRequest, Side, check_descriptors, is_gpu_copy_target,
    response_head,
};

const SIZE: &str = "4194304";

/// Valid copy fields: 4 MiB allocations, 4096 bytes from offset 100 to 2048.
const FIELDS: [(&str, &str); 5] = [
    ("Racer-Source-Allocation-Size", SIZE),
    ("Racer-Source-Offset", "100"),
    ("Racer-Destination-Allocation-Size", SIZE),
    ("Racer-Destination-Offset", "2048"),
    ("Racer-Copy-Length", "4096"),
];

fn head(method: &str, target: &str, fields: &[(&str, &str)]) -> MessageHead {
    let mut headers = vec![
        Header::new("Host", "racer"),
        Header::new("Content-Length", "0"),
    ];
    headers.extend(
        fields
            .iter()
            .map(|(name, value)| Header::new(*name, *value)),
    );
    MessageHead {
        start: StartLine::Request {
            method: method.into(),
            target: target.into(),
        },
        headers,
    }
}

fn parse(fields: &[(&str, &str)]) -> Result<GpuCopyRequest, Error> {
    gpu_copy::parse(&head("POST", GPU_COPY_PATH, fields), usize::MAX)
}

/// [`FIELDS`] with `name` replaced by `value`, or removed when `None`.
fn with(name: &str, value: Option<&'static str>) -> Vec<(&'static str, &'static str)> {
    let mut fields: Vec<_> = FIELDS
        .iter()
        .copied()
        .filter(|(field, _)| *field != name)
        .collect();
    if let Some(value) = value {
        let field = FIELDS.iter().find(|(field, _)| *field == name).unwrap().0;
        fields.push((field, value));
    }
    fields
}

#[test]
fn a_valid_copy_parses_both_sides() {
    assert_eq!(
        parse(&FIELDS),
        Ok(GpuCopyRequest {
            source: Side {
                allocation_size: 4 << 20,
                offset: 100,
            },
            destination: Side {
                allocation_size: 4 << 20,
                offset: 2048,
            },
            length: 4096,
        })
    );
    // Field names are case-insensitive, order does not matter, unknown
    // fields and client context are accepted and ignored.
    let mut fields: Vec<_> = FIELDS
        .iter()
        .rev()
        .map(|(name, value)| (name.to_ascii_lowercase(), *value))
        .collect();
    fields.push(("authorization".into(), "Bearer token"));
    fields.push(("Racer-Metadata".into(), "tenant=a"));
    fields.push(("Racer-Gpu-Uuid".into(), "ignored"));
    fields.push(("Range".into(), "ignored"));
    let fields: Vec<(&str, &str)> = fields.iter().map(|(n, v)| (n.as_str(), *v)).collect();
    assert_eq!(parse(&fields), parse(&FIELDS));
}

#[test]
fn windows_may_end_exactly_at_the_allocation_end() {
    let request = parse(&[
        ("Racer-Source-Allocation-Size", "8"),
        ("Racer-Source-Offset", "0"),
        ("Racer-Destination-Allocation-Size", "16"),
        ("Racer-Destination-Offset", "8"),
        ("Racer-Copy-Length", "8"),
    ])
    .unwrap();
    assert_eq!(request.destination.offset + request.length, 16);
    let max = i64::MAX.to_string();
    let max = max.as_str();
    assert!(
        parse(&[
            ("Racer-Source-Allocation-Size", max),
            ("Racer-Source-Offset", "0"),
            ("Racer-Destination-Allocation-Size", max),
            ("Racer-Destination-Offset", "1"),
            ("Racer-Copy-Length", "9223372036854775806"),
        ])
        .is_ok()
    );
}

#[test]
fn every_field_is_required_once_and_canonical() {
    for (name, _) in FIELDS {
        assert_eq!(
            parse(&with(name, None)),
            Err(Error::InvalidRequest),
            "{name} missing"
        );
        for value in ["", " 1", "1 ", "+1", "-1", "01", "0x10", "1.0", "1e3", "١"] {
            assert_eq!(
                parse(&with(name, Some(value))),
                Err(Error::InvalidRequest),
                "{name}: {value:?}"
            );
        }
        // Past the largest wire integer, and past u64.
        for value in ["9223372036854775808", "18446744073709551616"] {
            assert_eq!(
                parse(&with(name, Some(value))),
                Err(Error::InvalidRequest),
                "{name}: {value}"
            );
        }
        let mut repeated = FIELDS.to_vec();
        repeated.push(*FIELDS.iter().find(|(field, _)| *field == name).unwrap());
        assert_eq!(parse(&repeated), Err(Error::InvalidRequest), "{name} twice");
    }
}

#[test]
fn length_must_be_nonzero_and_fit_both_allocations() {
    assert_eq!(
        parse(&with("Racer-Copy-Length", Some("0"))),
        Err(Error::InvalidRequest)
    );
    for (name, value) in [
        // 2048 + 4096 > 6143.
        ("Racer-Destination-Allocation-Size", "6143"),
        // 100 + 4096 > 4195.
        ("Racer-Source-Allocation-Size", "4195"),
        ("Racer-Source-Offset", SIZE),
        ("Racer-Destination-Offset", SIZE),
        ("Racer-Copy-Length", "4194305"),
    ] {
        assert_eq!(
            parse(&with(name, Some(value))),
            Err(Error::InvalidRequest),
            "{name}: {value}"
        );
    }
    // Fields are wire integers, so offset + length cannot wrap; at the
    // largest values it still ends past the largest allocation.
    let max = i64::MAX.to_string();
    let max = max.as_str();
    for (offset, length) in [(max, "1"), (max, max), ("1", max)] {
        let fields = [
            ("Racer-Source-Allocation-Size", max),
            ("Racer-Source-Offset", offset),
            ("Racer-Destination-Allocation-Size", max),
            ("Racer-Destination-Offset", "0"),
            ("Racer-Copy-Length", length),
        ];
        assert_eq!(
            parse(&fields),
            Err(Error::InvalidRequest),
            "{offset}+{length}"
        );
        let fields = [
            ("Racer-Source-Allocation-Size", max),
            ("Racer-Source-Offset", "0"),
            ("Racer-Destination-Allocation-Size", max),
            ("Racer-Destination-Offset", offset),
            ("Racer-Copy-Length", length),
        ];
        assert_eq!(
            parse(&fields),
            Err(Error::InvalidRequest),
            "{offset}+{length}"
        );
    }
}

#[test]
fn the_route_needs_post_an_empty_body_and_a_plain_head() {
    for method in ["GET", "HEAD", "PUT", "DELETE", "post"] {
        assert_eq!(
            gpu_copy::parse(&head(method, GPU_COPY_PATH, &FIELDS), usize::MAX),
            Err(Error::MethodNotAllowed),
            "{method}"
        );
    }
    // The method is checked before anything else.
    assert_eq!(
        gpu_copy::parse(&head("GET", GPU_COPY_PATH, &[]), usize::MAX),
        Err(Error::MethodNotAllowed)
    );
    for target in ["/v1/gpu-copies?x=1", "/v1/gpu-copies/", "/v1/gpu-copies/a"] {
        assert_eq!(
            gpu_copy::parse(&head("POST", target, &FIELDS), usize::MAX),
            Err(Error::InvalidRequest),
            "{target}"
        );
    }
    let mut no_length = head("POST", GPU_COPY_PATH, &FIELDS);
    no_length.headers.retain(|h| h.name != "Content-Length");
    assert_eq!(
        gpu_copy::parse(&no_length, usize::MAX),
        Err(Error::InvalidRequest)
    );
    let mut wrong_host = head("POST", GPU_COPY_PATH, &FIELDS);
    wrong_host.headers[0] = Header::new("Host", "example");
    assert_eq!(
        gpu_copy::parse(&wrong_host, usize::MAX),
        Err(Error::InvalidRequest)
    );
    for extra in [
        ("Content-Length", "0"),
        ("Content-Length", "1"),
        ("Host", "racer"),
        ("Transfer-Encoding", "chunked"),
        ("Expect", "100-continue"),
        ("Connection", "upgrade"),
        ("Authorization", " x"),
        ("Racer-Metadata", ""),
    ] {
        let mut fields = FIELDS.to_vec();
        fields.push(extra);
        assert_eq!(parse(&fields), Err(Error::InvalidRequest), "{extra:?}");
    }
    let mut body = head("POST", GPU_COPY_PATH, &FIELDS);
    body.headers[1] = Header::new("Content-Length", "4");
    assert_eq!(
        gpu_copy::parse(&body, usize::MAX),
        Err(Error::InvalidRequest)
    );
    assert_eq!(
        gpu_copy::parse(&head("POST", GPU_COPY_PATH, &FIELDS), 64),
        Err(Error::HeaderTooLarge)
    );
}

#[test]
fn route_selection_covers_only_the_copy_path() {
    for target in [
        "/v1/gpu-copies",
        "/v1/gpu-copies?x",
        "/v1/gpu-copies/",
        "/v1/gpu-copies/a",
    ] {
        assert!(is_gpu_copy_target(target), "{target}");
    }
    for target in ["/v1/gpu-copiesx", "/v1/gpu-copy", "/v1/objects/abc", "/"] {
        assert!(!is_gpu_copy_target(target), "{target}");
    }
}

#[test]
fn exactly_two_descriptors_are_required() {
    assert_eq!(check_descriptors(2, false), Ok(()));
    for (count, truncated) in [(0, false), (1, false), (3, false), (2, true), (0, true)] {
        assert_eq!(
            check_descriptors(count, truncated),
            Err(Error::InvalidRequest),
            "{count} {truncated}"
        );
    }
}

#[test]
fn responses_name_the_destination_state_and_close() {
    for (status, state) in [
        (200, "done"),
        (400, "untouched"),
        (405, "untouched"),
        (431, "untouched"),
        (501, "untouched"),
        (503, "untouched"),
        (500, "unknown"),
    ] {
        let head = response_head(status);
        assert!(
            matches!(head.start, StartLine::Response { status: found } if found == status),
            "{status}"
        );
        let field = |name: &str| {
            head.headers
                .iter()
                .find(|h| h.name.eq_ignore_ascii_case(name))
                .map(|h| String::from_utf8(h.value.clone()).unwrap())
        };
        assert_eq!(field("Racer-Gpu-Copy").as_deref(), Some(state), "{status}");
        assert_eq!(field("Content-Length").as_deref(), Some("0"));
        assert_eq!(field("Connection").as_deref(), Some("close"));
        assert_eq!(field("Allow").as_deref(), (status == 405).then_some("POST"));
    }
    assert_eq!(CopyState::Done.as_str(), "done");
    assert_eq!(CopyState::for_status(503), CopyState::Untouched);
}
