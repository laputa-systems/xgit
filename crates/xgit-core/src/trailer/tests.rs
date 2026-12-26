use super::*;
use crate::config::Config;
use crate::environment::Environment;

#[test]
fn signoff_and_aliases_round_trip() {
    let config = Config::default();
    let environment = Environment::default();
    let mut message = b"subject\n\nbody\n".to_vec();
    append_signoff(&mut message, 0, false, &config, &environment, b"#", b"C O Mitter <c@example.com>").unwrap();
    assert_eq!(message, b"subject\n\nbody\n\nSigned-off-by: C O Mitter <c@example.com>\n");
    let mut again = message.clone();
    append_signoff(&mut again, 0, false, &config, &environment, b"#", b"C O Mitter <c@example.com>").unwrap();
    assert_eq!(again, message);
}
