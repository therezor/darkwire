//! The device bundle's constants: every one resolves, and the list is the
//! bundle.

use std::collections::BTreeSet;

use darkwire_i18n::{DEFAULT_LOCALE, Translator, args, device_bundle, device_keys};

use crate::keys::base_key;

#[test]
fn every_device_constant_resolves_to_a_string_in_the_bundle() {
    let t = Translator::device(DEFAULT_LOCALE);
    for key in device_keys::ALL {
        // `count` is harmless on a singular key and required on a plural one.
        for count in [1_i64, 2] {
            assert!(
                t.has(key, args!["count" => count]),
                "{key} has no template for count {count}"
            );
        }
    }
}

#[test]
fn the_device_list_is_the_bundle_with_plural_suffixes_stripped_sorted_once() {
    let bundle = device_bundle(DEFAULT_LOCALE).unwrap();
    let expected: BTreeSet<&str> = bundle.iter().map(|(key, _)| base_key(key)).collect();
    assert_eq!(
        device_keys::ALL.to_vec(),
        expected.into_iter().collect::<Vec<_>>()
    );
}

#[test]
fn device_strings_are_not_the_cli_strings() {
    let t = Translator::device(DEFAULT_LOCALE);
    assert_eq!(t.t(device_keys::chat::SEND, &[]), "send");
    assert_eq!(
        t.t(device_keys::approval::LEFT, args!["seconds" => 9_i64]),
        "9 s left"
    );
    assert!(!Translator::cli(DEFAULT_LOCALE).has(device_keys::chat::SEND, &[]));
}
