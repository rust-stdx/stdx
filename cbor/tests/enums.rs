#![cfg(all(feature = "alloc", feature = "derive"))]

use cbor::{Decode, Encode};

fn hex<T: Encode>(value: &T) -> Vec<u8> {
    cbor::to_vec(value)
}

fn roundtrip<T>(value: T)
where
    T: Encode + PartialEq + core::fmt::Debug,
    for<'a> T: Decode<'a>,
{
    let bytes = cbor::to_vec(&value);
    assert_eq!(cbor::encoded_len(&value), bytes.len());
    let decoded: T = cbor::from_slice(&bytes).unwrap();
    assert_eq!(decoded, value);
}

// ---------- field keys in map-mode enums ----------

#[derive(Debug, PartialEq, Encode, Decode)]
enum ExternalNamedKeys {
    V {
        #[cbor(key = 0)]
        a: u64,
        #[cbor(key = 1)]
        b: u64,
    },
}

#[test]
fn external_named_fields_use_integer_keys() {
    let value = ExternalNamedKeys::V {
        a: 1,
        b: 2,
    };
    assert_eq!(hex(&value), vec![0xa1, 0x61, b'V', 0xa2, 0x00, 0x01, 0x01, 0x02]);
    roundtrip(value);
}

#[derive(Debug, PartialEq, Encode, Decode)]
enum IntegerNamedKeys {
    #[cbor(key = 4)]
    V {
        #[cbor(key = 0)]
        a: u64,
        #[cbor(key = 1)]
        b: u64,
    },
}

#[test]
fn integer_keyed_enum_named_fields_use_integer_keys() {
    let value = IntegerNamedKeys::V {
        a: 1,
        b: 2,
    };
    assert_eq!(hex(&value), vec![0xa1, 0x04, 0xa2, 0x00, 0x01, 0x01, 0x02]);
    roundtrip(value);
}

#[derive(Debug, PartialEq, Encode, Decode)]
enum ExternalMixedPayloads {
    Named {
        #[cbor(key = 7)]
        a: u64,
    },
    Newtype(u64),
}

#[test]
fn field_keys_are_independent_of_variant_payload_shape() {
    let named = ExternalMixedPayloads::Named {
        a: 9,
    };
    assert_eq!(hex(&named), vec![0xa1, 0x65, b'N', b'a', b'm', b'e', b'd', 0xa1, 0x07, 0x09]);
    roundtrip(named);
    roundtrip(ExternalMixedPayloads::Newtype(3));
}

// ---------- canonical ordering ----------

#[derive(Debug, PartialEq, Encode, Decode)]
enum ExternalOutOfOrder {
    V { z: u64, a: u64 },
}

#[derive(Debug, PartialEq, Encode, Decode)]
#[cbor(declaration_order)]
enum ExternalDeclarationOrder {
    V { z: u64, a: u64 },
}

#[test]
fn named_variant_fields_are_canonically_sorted_by_default() {
    let value = ExternalOutOfOrder::V {
        z: 1,
        a: 2,
    };
    let bytes = hex(&value);
    assert_eq!(bytes, vec![0xa1, 0x61, b'V', 0xa2, 0x61, b'a', 0x02, 0x61, b'z', 0x01]);
    assert!(cbor::validate_canonical(&bytes).is_ok());
    assert_eq!(cbor::try_to_canonical_vec(&value).unwrap(), bytes);
    roundtrip(value);
}

#[test]
fn declaration_order_is_honored_for_named_variant_fields() {
    let value = ExternalDeclarationOrder::V {
        z: 1,
        a: 2,
    };
    let bytes = hex(&value);
    assert_eq!(bytes, vec![0xa1, 0x61, b'V', 0xa2, 0x61, b'z', 0x01, 0x61, b'a', 0x02]);
    assert!(cbor::validate_canonical(&bytes).is_err());
    assert!(cbor::try_to_canonical_vec(&value).is_err());
    roundtrip(value);
}

#[derive(Debug, PartialEq, Encode, Decode)]
enum IntegerOutOfOrder {
    #[cbor(key = 4)]
    V {
        #[cbor(key = 10)]
        z: u64,
        #[cbor(key = 2)]
        a: u64,
    },
}

#[test]
fn named_variant_integer_keys_are_canonically_sorted() {
    let value = IntegerOutOfOrder::V {
        z: 1,
        a: 2,
    };
    let bytes = hex(&value);
    assert_eq!(bytes, vec![0xa1, 0x04, 0xa2, 0x02, 0x02, 0x0a, 0x01]);
    assert!(cbor::validate_canonical(&bytes).is_ok());
    assert_eq!(cbor::try_to_canonical_vec(&value).unwrap(), bytes);
    roundtrip(value);
}

// ---------- omission and defaults ----------

fn is_zero(value: &u64) -> bool {
    *value == 0
}

#[derive(Debug, PartialEq, Encode, Decode)]
enum ExternalOmission {
    V {
        #[cbor(key = 0)]
        a: u64,
        #[cbor(key = 1)]
        #[cbor(skip_if_none)]
        optional: Option<u64>,
        #[cbor(key = 2)]
        #[cbor(skip_if = "is_zero")]
        zero: u64,
    },
}

#[test]
fn named_variant_fields_honor_conditional_omission() {
    let value = ExternalOmission::V {
        a: 1,
        optional: None,
        zero: 0,
    };
    let bytes = hex(&value);
    assert_eq!(bytes, vec![0xa1, 0x61, b'V', 0xa1, 0x00, 0x01]);
    assert_eq!(cbor::from_slice::<ExternalOmission>(&bytes).unwrap(), value);
    roundtrip(value);

    let value = ExternalOmission::V {
        a: 1,
        optional: Some(2),
        zero: 3,
    };
    let bytes = hex(&value);
    assert_eq!(bytes, vec![0xa1, 0x61, b'V', 0xa3, 0x00, 0x01, 0x01, 0x02, 0x02, 0x03]);
    roundtrip(value);
}

#[derive(Debug, PartialEq, Encode, Decode)]
enum ExternalTupleSkip {
    V(u64, #[cbor(skip)] u64, u64),
}

#[test]
fn tuple_variant_skip_encodes_a_null_placeholder() {
    let value = ExternalTupleSkip::V(1, 2, 3);
    let bytes = hex(&value);
    assert_eq!(bytes, vec![0xa1, 0x61, b'V', 0x83, 0x01, 0xf6, 0x03]);
    assert_eq!(
        cbor::from_slice::<ExternalTupleSkip>(&bytes).unwrap(),
        ExternalTupleSkip::V(1, 0, 3)
    );
}

#[derive(Debug, PartialEq, Encode, Decode)]
enum IntegerTupleSkip {
    #[cbor(key = 4)]
    V(u64, #[cbor(skip)] u64, u64),
}

#[test]
fn integer_keyed_tuple_variant_skip_encodes_a_null_placeholder() {
    let value = IntegerTupleSkip::V(1, 2, 3);
    let bytes = hex(&value);
    assert_eq!(bytes, vec![0xa1, 0x04, 0x83, 0x01, 0xf6, 0x03]);
    assert_eq!(
        cbor::from_slice::<IntegerTupleSkip>(&bytes).unwrap(),
        IntegerTupleSkip::V(1, 0, 3)
    );
}

// ---------- tagged enum interactions ----------

#[derive(Debug, PartialEq, Encode, Decode)]
#[cbor(tagged)]
#[cbor(deny_unknown_fields)]
enum TaggedDenyUnknown {
    V {
        #[cbor(key = 0)]
        a: u64,
    },
}

#[test]
fn tagged_enum_honors_deny_unknown_fields() {
    assert_eq!(
        cbor::from_slice::<TaggedDenyUnknown>(&[0x82, 0x00, 0xa1, 0x00, 0x01]).unwrap(),
        TaggedDenyUnknown::V {
            a: 1
        }
    );
    let error = cbor::from_slice::<TaggedDenyUnknown>(&[0x82, 0x00, 0xa2, 0x00, 0x01, 0x01, 0x02]).unwrap_err();
    assert!(error.to_string().contains("unknown field"), "{error}");
}

#[derive(Debug, PartialEq, Encode, Decode)]
#[cbor(tagged)]
enum TaggedOmission {
    V {
        #[cbor(key = 0)]
        a: u64,
        #[cbor(key = 1)]
        #[cbor(skip_if_none)]
        optional: Option<u64>,
        #[cbor(key = 2)]
        #[cbor(skip_if = "is_zero")]
        zero: u64,
    },
}

#[test]
fn tagged_named_fields_honor_conditional_omission() {
    let value = TaggedOmission::V {
        a: 1,
        optional: None,
        zero: 0,
    };
    assert_eq!(hex(&value), vec![0x82, 0x00, 0xa1, 0x00, 0x01]);
    roundtrip(value);

    let value = TaggedOmission::V {
        a: 1,
        optional: Some(2),
        zero: 3,
    };
    assert_eq!(hex(&value), vec![0x82, 0x00, 0xa3, 0x00, 0x01, 0x01, 0x02, 0x02, 0x03]);
    roundtrip(value);
}

#[derive(Debug, PartialEq, Encode, Decode)]
#[cbor(tagged)]
enum TaggedOrder {
    V {
        #[cbor(key = 10)]
        z: u64,
        #[cbor(key = 2)]
        a: u64,
    },
}

#[derive(Debug, PartialEq, Encode, Decode)]
#[cbor(tagged)]
#[cbor(declaration_order)]
enum TaggedDeclarationOrder {
    V {
        #[cbor(key = 10)]
        z: u64,
        #[cbor(key = 2)]
        a: u64,
    },
}

#[test]
fn tagged_named_fields_are_canonically_sorted_unless_requested_otherwise() {
    let value = TaggedOrder::V {
        z: 1,
        a: 2,
    };
    let bytes = hex(&value);
    assert_eq!(bytes, vec![0x82, 0x00, 0xa2, 0x02, 0x02, 0x0a, 0x01]);
    assert!(cbor::validate_canonical(&bytes).is_ok());
    roundtrip(value);

    let value = TaggedDeclarationOrder::V {
        z: 1,
        a: 2,
    };
    let bytes = hex(&value);
    assert_eq!(bytes, vec![0x82, 0x00, 0xa2, 0x0a, 0x01, 0x02, 0x02]);
    assert!(cbor::validate_canonical(&bytes).is_err());
    roundtrip(value);
}

// ---------- unknown and duplicate keys ----------

#[derive(Debug, PartialEq, Encode, Decode)]
#[cbor(deny_unknown_fields)]
enum ExternalDenyUnknown {
    V {
        #[cbor(key = 0)]
        a: u64,
    },
}

#[test]
fn integer_keyed_named_fields_honor_deny_unknown_fields() {
    let error = cbor::from_slice::<ExternalDenyUnknown>(&[0xa1, 0x61, b'V', 0xa2, 0x00, 0x01, 0x01, 0x02]).unwrap_err();
    assert!(error.to_string().contains("unknown field"), "{error}");
}

#[test]
fn duplicate_inner_keys_are_rejected() {
    let error = cbor::from_slice::<ExternalNamedKeys>(&[0xa1, 0x61, b'V', 0xa2, 0x00, 0x01, 0x00, 0x02]).unwrap_err();
    assert!(error.to_string().contains("duplicate"), "{error}");
}

// ---------- embedded structs with integer keys ----------

#[derive(Debug, PartialEq, Encode, Decode)]
struct Inner {
    #[cbor(key = 0)]
    a: u64,
    #[cbor(key = 1)]
    b: u64,
}

#[derive(Debug, PartialEq, Encode, Decode)]
enum ExternalEmbedded {
    V(Inner),
}

#[derive(Debug, PartialEq, Encode, Decode)]
#[cbor(tagged)]
enum TaggedEmbedded {
    V(Inner),
}

#[test]
fn embedded_integer_keyed_structs_roundtrip_in_map_and_tagged_enums() {
    let value = ExternalEmbedded::V(Inner {
        a: 1,
        b: 2,
    });
    assert_eq!(hex(&value), vec![0xa1, 0x61, b'V', 0xa2, 0x00, 0x01, 0x01, 0x02]);
    roundtrip(value);

    let value = TaggedEmbedded::V(Inner {
        a: 1,
        b: 2,
    });
    assert_eq!(hex(&value), vec![0x82, 0x00, 0xa1, 0x00, 0xa2, 0x00, 0x01, 0x01, 0x02]);
    roundtrip(value);
}

#[derive(Debug, PartialEq, Encode, Decode)]
enum ExternalSkippedField {
    V {
        #[cbor(key = 0)]
        a: u64,
        #[cbor(skip)]
        ignored: u64,
        #[cbor(key = 2)]
        b: u64,
    },
}

#[test]
fn named_map_field_skip_omits_the_field_and_defaults_on_decode() {
    let value = ExternalSkippedField::V {
        a: 1,
        ignored: 9,
        b: 2,
    };
    let bytes = hex(&value);
    assert_eq!(bytes, vec![0xa1, 0x61, b'V', 0xa2, 0x00, 0x01, 0x02, 0x02]);
    assert_eq!(
        cbor::from_slice::<ExternalSkippedField>(&bytes).unwrap(),
        ExternalSkippedField::V {
            a: 1,
            ignored: 0,
            b: 2
        }
    );
}

#[derive(Debug, PartialEq, Encode, Decode)]
enum NegativeInnerKeys {
    #[cbor(key = 4)]
    V {
        #[cbor(key = -1)]
        a: u64,
        #[cbor(key = -24)]
        b: u64,
    },
}

#[test]
fn named_map_fields_support_negative_integer_keys() {
    let value = NegativeInnerKeys::V {
        a: 1,
        b: 2,
    };
    let bytes = hex(&value);
    assert_eq!(bytes, vec![0xa1, 0x04, 0xa2, 0x20, 0x01, 0x37, 0x02]);
    assert!(cbor::validate_canonical(&bytes).is_ok());
    roundtrip(value);
}

#[derive(Debug, PartialEq, Encode, Decode)]
enum WideInnerKeys {
    #[cbor(key = 4)]
    V {
        #[cbor(key = 1000)]
        big: u64,
        #[cbor(key = 2)]
        small: u64,
    },
}

#[test]
fn named_map_fields_sort_multi_byte_keys_by_encoded_order() {
    let value = WideInnerKeys::V {
        big: 1,
        small: 2,
    };
    let bytes = hex(&value);
    assert_eq!(bytes, vec![0xa1, 0x04, 0xa2, 0x02, 0x02, 0x19, 0x03, 0xe8, 0x01]);
    assert!(cbor::validate_canonical(&bytes).is_ok());
    roundtrip(value);
}

#[derive(Debug, PartialEq, Encode, Decode)]
#[cbor(rename_all = "camelCase")]
enum RenamedExternal {
    SomeVariant {
        #[cbor(key = 0)]
        a: u64,
    },
}

#[test]
fn rename_all_still_applies_to_external_variant_names_with_integer_fields() {
    let value = RenamedExternal::SomeVariant {
        a: 1,
    };
    assert_eq!(
        hex(&value),
        vec![
            0xa1, 0x6b, b's', b'o', b'm', b'e', b'V', b'a', b'r', b'i', b'a', b'n', b't', 0xa1, 0x00, 0x01
        ]
    );
    roundtrip(value);
}

#[derive(Debug, PartialEq, Encode, Decode)]
#[cbor(rename_all = "camelCase")]
enum RenamedInnerText {
    #[cbor(key = 4)]
    V { some_field: u64 },
}

#[test]
fn rename_all_applies_to_text_fields_of_integer_keyed_enum_variants() {
    let value = RenamedInnerText::V {
        some_field: 1,
    };
    assert_eq!(
        hex(&value),
        vec![
            0xa1, 0x04, 0xa1, 0x69, b's', b'o', b'm', b'e', b'F', b'i', b'e', b'l', b'd', 0x01
        ]
    );
    roundtrip(value);
}

#[derive(Debug, PartialEq, Encode, Decode)]
enum ExternalTupleBytes {
    V(u64, #[cbor(bytes)] Vec<u8>),
}

#[derive(Debug, PartialEq, Encode, Decode)]
#[cbor(array)]
enum ArrayBytes {
    V(#[cbor(bytes)] Vec<u8>),
}

#[test]
fn bytes_attribute_is_honored_on_tuple_and_array_variant_fields() {
    let value = ExternalTupleBytes::V(1, vec![2, 3]);
    assert_eq!(hex(&value), vec![0xa1, 0x61, b'V', 0x82, 0x01, 0x42, 0x02, 0x03]);
    roundtrip(value);

    let value = ArrayBytes::V(vec![2, 3]);
    assert_eq!(hex(&value), vec![0x82, 0x00, 0x42, 0x02, 0x03]);
    roundtrip(value);
}

#[derive(Debug, PartialEq, Encode, Decode)]
enum ExternalNamedBytes {
    V {
        #[cbor(key = 0)]
        #[cbor(bytes)]
        data: Vec<u8>,
    },
}

#[test]
fn bytes_attribute_is_honored_on_named_map_variant_fields() {
    let value = ExternalNamedBytes::V {
        data: vec![2, 3],
    };
    assert_eq!(hex(&value), vec![0xa1, 0x61, b'V', 0xa1, 0x00, 0x42, 0x02, 0x03]);
    roundtrip(value);
}
