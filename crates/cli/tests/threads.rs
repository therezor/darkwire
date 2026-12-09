use darkwire::i18n::Env;
use darkwire::threads::{MAX_BLOCKING_THREADS, max_blocking_threads};
use darkwire_core::ErrorKind;

fn with(value: &str) -> Env {
    let mut env = Env::empty();
    env.set(MAX_BLOCKING_THREADS, value);
    env
}

#[test]
fn tokio_keeps_its_own_default_unless_the_variable_names_one() {
    assert_eq!(max_blocking_threads(&Env::empty()).unwrap(), None);
    assert_eq!(max_blocking_threads(&with("")).unwrap(), None);
    assert_eq!(
        max_blocking_threads(&with(" 16 "))
            .unwrap()
            .map(std::num::NonZeroUsize::get),
        Some(16)
    );
}

#[test]
fn a_cap_that_is_not_a_whole_number_above_zero_is_refused_by_name() {
    for value in ["0", "-1", "lots", "1.5"] {
        let error = max_blocking_threads(&with(value)).unwrap_err();
        assert_eq!(error.kind, ErrorKind::Config, "{value}");
        assert!(error.message.contains(MAX_BLOCKING_THREADS), "{value}");
    }
}
