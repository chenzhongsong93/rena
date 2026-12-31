//! JSON 兼容 `i128` 编解码（规避 `serde_json::Value` 与 `#[serde(tag)]` 的 `i128 is not supported`）。

use serde::{de, Deserialize, Deserializer, Serialize, Serializer};
use std::collections::BTreeMap;
use std::fmt;

pub fn serialize<S: Serializer>(v: &i128, s: S) -> Result<S::Ok, S::Error> {
    if let Ok(n) = i64::try_from(*v) {
        s.serialize_i64(n)
    } else {
        s.serialize_str(&v.to_string())
    }
}

pub fn deserialize<'de, D: Deserializer<'de>>(d: D) -> Result<i128, D::Error> {
    struct Vis;
    impl de::Visitor<'_> for Vis {
        type Value = i128;
        fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            f.write_str("an integer (i64/u64/i128) or decimal integer string")
        }
        fn visit_i64<E: de::Error>(self, v: i64) -> Result<i128, E> {
            Ok(i128::from(v))
        }
        fn visit_u64<E: de::Error>(self, v: u64) -> Result<i128, E> {
            Ok(i128::from(v))
        }
        fn visit_i128<E: de::Error>(self, v: i128) -> Result<i128, E> {
            Ok(v)
        }
        fn visit_u128<E: de::Error>(self, v: u128) -> Result<i128, E> {
            i128::try_from(v).map_err(|_| E::custom("u128 out of i128 range"))
        }
        fn visit_str<E: de::Error>(self, v: &str) -> Result<i128, E> {
            v.trim().parse::<i128>().map_err(E::custom)
        }
    }
    d.deserialize_any(Vis)
}

pub mod opt {
    use super::*;

    pub fn serialize<S: Serializer>(v: &Option<i128>, s: S) -> Result<S::Ok, S::Error> {
        match v {
            Some(n) => super::serialize(n, s),
            None => s.serialize_none(),
        }
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(d: D) -> Result<Option<i128>, D::Error> {
        struct Vis;
        impl<'de> de::Visitor<'de> for Vis {
            type Value = Option<i128>;
            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("null, integer, or decimal integer string")
            }
            fn visit_none<E: de::Error>(self) -> Result<Option<i128>, E> {
                Ok(None)
            }
            fn visit_unit<E: de::Error>(self) -> Result<Option<i128>, E> {
                Ok(None)
            }
            fn visit_some<D2: Deserializer<'de>>(self, d: D2) -> Result<Option<i128>, D2::Error> {
                super::deserialize(d).map(Some)
            }
            fn visit_i64<E: de::Error>(self, v: i64) -> Result<Option<i128>, E> {
                Ok(Some(i128::from(v)))
            }
            fn visit_u64<E: de::Error>(self, v: u64) -> Result<Option<i128>, E> {
                Ok(Some(i128::from(v)))
            }
            fn visit_i128<E: de::Error>(self, v: i128) -> Result<Option<i128>, E> {
                Ok(Some(v))
            }
            fn visit_u128<E: de::Error>(self, v: u128) -> Result<Option<i128>, E> {
                i128::try_from(v)
                    .map(Some)
                    .map_err(|_| E::custom("u128 out of i128 range"))
            }
            fn visit_str<E: de::Error>(self, v: &str) -> Result<Option<i128>, E> {
                v.trim().parse::<i128>().map(Some).map_err(E::custom)
            }
        }
        d.deserialize_option(Vis)
    }
}

pub mod btreemap {
    use super::*;

    pub fn serialize<S: Serializer>(m: &BTreeMap<String, i128>, s: S) -> Result<S::Ok, S::Error> {
        use serde::ser::SerializeMap;
        let mut map = s.serialize_map(Some(m.len()))?;
        for (k, v) in m {
            struct Wrap(i128);
            impl Serialize for Wrap {
                fn serialize<SS: Serializer>(&self, ss: SS) -> Result<SS::Ok, SS::Error> {
                    super::serialize(&self.0, ss)
                }
            }
            map.serialize_entry(k, &Wrap(*v))?;
        }
        map.end()
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(
        d: D,
    ) -> Result<BTreeMap<String, i128>, D::Error> {
        struct Wrap(i128);
        impl<'de> Deserialize<'de> for Wrap {
            fn deserialize<DD: Deserializer<'de>>(dd: DD) -> Result<Self, DD::Error> {
                super::deserialize(dd).map(Wrap)
            }
        }
        let raw: BTreeMap<String, Wrap> = BTreeMap::deserialize(d)?;
        Ok(raw.into_iter().map(|(k, w)| (k, w.0)).collect())
    }
}
