use super::*;

fn argument_wire(arguments: &[&[u8]]) -> Vec<u8> {
    let mut out = Vec::new();
    for argument in arguments {
        let mut line = b"argument ".to_vec();
        line.extend_from_slice(argument);
        line.push(b'\n');
        pktline::write(&mut out, &line).unwrap();
    }
    pktline::write_flush(&mut out).unwrap();
    out
}

fn read_wire(bytes: &[u8]) -> Result<Vec<Vec<u8>>> {
    let mut input = bytes;
    read_arguments(&mut input)
}

#[test]
fn reads_argument_lines_until_flush() {
    let wire = argument_wire(&[b"--format=zip", b"--", b"HEAD", b"dir"]);
    assert_eq!(
        read_wire(&wire).unwrap(),
        vec![b"--format=zip".to_vec(), b"--".to_vec(), b"HEAD".to_vec(), b"dir".to_vec()]
    );
}

#[test]
fn input_ending_before_a_flush_is_an_error() {
    let mut input: &[u8] = b"000eargument x\n";
    assert_eq!(
        read_arguments(&mut input).unwrap_err(),
        Error::fatal("the remote end hung up unexpectedly")
    );
}

#[test]
fn an_empty_packet_ends_the_arguments() {
    let mut wire = Vec::new();
    pktline::write(&mut wire, b"argument HEAD\n").unwrap();
    pktline::write(&mut wire, b"").unwrap();
    pktline::write(&mut wire, b"argument later\n").unwrap();
    assert_eq!(read_wire(&wire).unwrap(), vec![b"HEAD".to_vec()]);
}

#[test]
fn refuses_lines_that_are_not_arguments() {
    let mut wire = Vec::new();
    pktline::write(&mut wire, b"nope\n").unwrap();
    assert_eq!(read_wire(&wire).unwrap_err(), Error::fatal("'argument' token or flush expected"));
}

#[test]
fn limits_the_argument_count_as_upstream_does() {
    let accepted: Vec<&[u8]> = vec![b"x"; 64];
    assert_eq!(read_wire(&argument_wire(&accepted)).unwrap().len(), 64);
    let refused: Vec<&[u8]> = vec![b"x"; 65];
    assert_eq!(read_wire(&argument_wire(&refused)).unwrap_err(), Error::fatal("Too many options (>63)"));
}

#[test]
fn validates_remote_options_like_parse_archive_args() {
    let cases = [
        (Options { remote: true, ..Options::default() }, "Unexpected option --remote"),
        (Options { exec: true, ..Options::default() }, "the option '--exec' requires '--remote'"),
        (Options { output: true, ..Options::default() }, "Unexpected option --output"),
    ];
    for (options, expected) in cases {
        match options.action() {
            Err(error) => assert_eq!(error, Error::fatal(expected)),
            Ok(_) => panic!("expected a refusal for {expected}"),
        }
    }
    let extras = Options {
        extras: vec![ExtraOption::File { arg: b"f".to_vec(), base: Vec::new() }],
        ..Options::default()
    };
    match extras.action() {
        Err(error) => assert_eq!(
            error,
            Error::fatal("options '--add-file' and '--remote' cannot be used together")
        ),
        Ok(_) => panic!("expected an add-file refusal"),
    }
    assert!(matches!(Options { verbose: true, ..Options::default() }.action(), Err(Error::Unsupported(_))));
}

#[test]
fn list_refuses_positional_arguments() {
    let options = Options { list: true, positional: vec![b"HEAD".to_vec()], ..Options::default() };
    match options.action() {
        Err(error) => assert_eq!(error, Error::fatal("extra command line parameter 'HEAD'")),
        Ok(_) => panic!("expected a refusal"),
    }
    assert!(matches!(Options { list: true, ..Options::default() }.action(), Ok(Action::List)));
}

#[test]
fn builds_a_remote_request_with_treeish_paths_and_extras() {
    let options = Options {
        format: Some(b"zip".to_vec()),
        prefix: Some(b"p/".to_vec()),
        extras: vec![ExtraOption::Virtual { arg: b"a:b".to_vec() }],
        worktree_attributes: true,
        mtime: Some(b"@0".to_vec()),
        compression_level: Some(0),
        positional: vec![b"HEAD".to_vec(), b"dir".to_vec()],
        ..Options::default()
    };
    let Action::Archive(request) = options.action().unwrap() else { panic!("expected an archive") };
    assert_eq!(request.format.as_deref(), Some(b"zip".as_slice()));
    assert_eq!(request.prefix.as_deref(), Some(b"p/".as_slice()));
    assert_eq!(request.treeish.as_deref(), Some(b"HEAD".as_slice()));
    assert_eq!(request.paths, vec![b"dir".to_vec()]);
    assert_eq!(request.mtime.as_deref(), Some(b"@0".as_slice()));
    assert_eq!(request.compression_level, Some(0));
    assert!(request.worktree_attributes);
    assert!(request.is_remote);
    assert!(!request.verbose);
    assert!(!request.list);
    assert_eq!(request.extras.len(), 1);
}

#[test]
fn sideband_writes_channel_one_packets_and_a_final_flush() {
    let mut wire = Vec::new();
    let large = vec![b'x'; pktline::MAX_DATA + 10];
    {
        let mut sideband = Sideband::new(&mut wire);
        assert_eq!(sideband.write(b"hello").unwrap(), 5);
        assert_eq!(sideband.write(&large).unwrap(), large.len());
        sideband.finish().unwrap();
    }
    let mut input: &[u8] = &wire;
    let mut joined = Vec::new();
    loop {
        match pktline::read(&mut input).unwrap() {
            Packet::Data(data) => {
                assert_eq!(data[0], 1);
                joined.extend_from_slice(&data[1..]);
            }
            Packet::Flush => break,
            other => panic!("unexpected packet {other:?}"),
        }
    }
    let mut expected = b"hello".to_vec();
    expected.extend_from_slice(&large);
    assert_eq!(joined, expected);
}

#[test]
fn a_writer_error_is_relayed_on_band_two_and_three() {
    let mut wire = Vec::new();
    let error = finish(&mut wire, Err(Error::fatal("no such ref: x"))).unwrap_err();
    assert_eq!(error, Error::fatal("sent error to the client: git upload-archive: archiver died with error"));
    let mut input: &[u8] = &wire;
    let Packet::Data(first) = pktline::read(&mut input).unwrap() else { panic!("expected band 2") };
    assert_eq!(first, b"\x02fatal: no such ref: x\n".to_vec());
    let Packet::Data(second) = pktline::read(&mut input).unwrap() else { panic!("expected band 3") };
    assert_eq!(second, b"\x03git upload-archive: archiver died with error".to_vec());
    assert!(matches!(pktline::read(&mut input), Err(pktline::ReadError::Closed)));
}
