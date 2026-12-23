mod backoff;
mod bstr;
mod btoi;
mod buffers;
mod str;

#[test]
fn git_is_space() {
    for byte in u8::MIN..=u8::MAX {
        assert_eq!(
            gix_utils::git_is_space(byte),
            b" \t\n\r".contains(&byte),
            "only space, horizontal tab, newline and carriage return are Git whitespace, got {byte:#04x}"
        );
    }
}

#[test]
fn biased_offsets_reject_overflow_before_consuming_another_byte() -> std::io::Result<()> {
    use gix_utils::decode::leb64_from_read;

    let max = [0x80, 0xfe, 0xfe, 0xfe, 0xfe, 0xfe, 0xfe, 0xfe, 0xfe, 0x7f];
    assert_eq!(leb64_from_read(max.as_slice())?, (u64::MAX, 10));
    let mut overflow = &[0x80; 11][..];
    assert_eq!(
        leb64_from_read(&mut overflow).unwrap_err().kind(),
        std::io::ErrorKind::InvalidData
    );
    assert_eq!(overflow, &[0x80], "the next field must not be consumed");
    assert_eq!(
        leb64_from_read(&[0x80; 9][..]).unwrap_err().kind(),
        std::io::ErrorKind::UnexpectedEof
    );
    Ok(())
}
