// Copyright 2026 RisingWave Labs
//
// Licensed under the Apache License, Version 2.0 (the "License");
// you may not use this file except in compliance with the License.
// You may obtain a copy of the License at
//
//     http://www.apache.org/licenses/LICENSE-2.0
//
// Unless required by applicable law or agreed to in writing, software
// distributed under the License is distributed on an "AS IS" BASIS,
// WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
// See the License for the specific language governing permissions and
// limitations under the License.

use std::str::FromStr;

use chrono::{DateTime, Utc};
use mongodb::bson::Bson;
use risingwave_common::types::{
    DataType, Decimal, Int256, JsonbVal, ListValue, ScalarImpl, StructValue, Timestamp,
};
use thiserror_ext::AsReport;

use super::{AccessError, AccessResult};

/// Parses a value in `MongoDB` Extended JSON v2, either canonical or relaxed.
pub fn parse_extjson(value: serde_json::Value) -> AccessResult<Bson> {
    Bson::try_from(value).map_err(|e| AccessError::Uncategorized {
        message: format!("invalid MongoDB Extended JSON v2: {}", e.as_report()),
    })
}

/// Same as [`bson_to_datum`], except that the result is never SQL `NULL`.
pub fn bson_id_to_datum(type_expected: &DataType, id: Bson) -> AccessResult {
    match (type_expected, id) {
        (DataType::Jsonb, id) => Ok(Some(bson_to_jsonb(id))),
        (_, Bson::Null) => Err(type_error(type_expected, &Bson::Null)),
        (_, id) => bson_to_datum(type_expected, id),
    }
}

pub fn bson_to_datum(type_expected: &DataType, bson: Bson) -> AccessResult {
    let scalar = match (type_expected, bson) {
        (_, Bson::Null) => return Ok(None),

        (DataType::Jsonb, bson) => bson_to_jsonb(bson),
        (DataType::Boolean, Bson::Boolean(v)) => ScalarImpl::Bool(v),
        (DataType::Varchar, Bson::String(v)) => ScalarImpl::Utf8(v.into()),
        (DataType::Varchar, Bson::ObjectId(v)) => ScalarImpl::Utf8(v.to_hex().into()),
        (DataType::Bytea, Bson::Binary(v)) => ScalarImpl::Bytea(v.bytes.into()),

        (DataType::Int16, Bson::Int32(v)) => {
            let v = i16::try_from(v).map_err(|_| type_error(type_expected, &Bson::Int32(v)))?;
            ScalarImpl::Int16(v)
        }
        (DataType::Int32, Bson::Int32(v)) => ScalarImpl::Int32(v),
        // Relaxed mode does not distinguish int32 from int64, and Debezium always uses it for keys.
        (DataType::Int64, Bson::Int32(v)) => ScalarImpl::Int64(v.into()),
        (DataType::Int64, Bson::Int64(v)) => ScalarImpl::Int64(v),
        (DataType::Int256, Bson::Int32(v)) => ScalarImpl::Int256(Int256::from(v)),
        (DataType::Int256, Bson::Int64(v)) => ScalarImpl::Int256(Int256::from(v)),
        (DataType::Float32, Bson::Double(v)) => ScalarImpl::Float32((v as f32).into()),
        (DataType::Float64, Bson::Double(v)) => ScalarImpl::Float64(v.into()),
        (DataType::Decimal, Bson::Decimal128(v)) => {
            let decimal = Decimal::from_str(&v.to_string())
                .map_err(|_| type_error(type_expected, &Bson::Decimal128(v)))?;
            ScalarImpl::Decimal(decimal)
        }

        (
            DataType::Date | DataType::Timestamp | DataType::Timestamptz,
            bson @ (Bson::DateTime(_) | Bson::Timestamp(_)),
        ) => {
            let datetime = bson_to_chrono(&bson).ok_or_else(|| type_error(type_expected, &bson))?;
            match type_expected {
                DataType::Date => ScalarImpl::Date(datetime.date_naive().into()),
                DataType::Timestamp => ScalarImpl::Timestamp(Timestamp::from(datetime.naive_utc())),
                _ => ScalarImpl::Timestamptz(datetime.into()),
            }
        }

        (DataType::Struct(struct_type), Bson::Document(mut doc)) => {
            let fields = struct_type
                .iter()
                .map(|(name, field_type)| {
                    let field = doc.remove(name).ok_or_else(|| AccessError::Undefined {
                        name: name.to_owned(),
                        path: type_expected.to_string(),
                    })?;
                    bson_to_datum(field_type, field)
                })
                .collect::<AccessResult<Vec<_>>>()?;
            ScalarImpl::Struct(StructValue::new(fields))
        }
        (DataType::List(list_type), Bson::Array(items)) => {
            let elem_type = list_type.elem();
            let mut builder = elem_type.create_array_builder(items.len());
            for item in items {
                builder.append(bson_to_datum(elem_type, item)?);
            }
            ScalarImpl::List(ListValue::new(builder.finish()))
        }

        (_, bson) => return Err(type_error(type_expected, &bson)),
    };
    Ok(Some(scalar))
}

/// Always canonical, so that an `_id` compares equal between a relaxed key and a canonical value.
fn bson_to_jsonb(bson: Bson) -> ScalarImpl {
    ScalarImpl::Jsonb(JsonbVal::from(bson.into_canonical_extjson()))
}

/// Returns `None` if out of range, unlike `mongodb::bson::DateTime::to_chrono` which saturates.
fn bson_to_chrono(bson: &Bson) -> Option<DateTime<Utc>> {
    match bson {
        Bson::DateTime(v) => DateTime::from_timestamp_millis(v.timestamp_millis()),
        Bson::Timestamp(v) => DateTime::from_timestamp(v.time.into(), 0),
        _ => None,
    }
}

fn type_error(type_expected: &DataType, bson: &Bson) -> AccessError {
    AccessError::TypeError {
        expected: type_expected.to_string(),
        got: format!("{:?}", bson.element_type()),
        value: bson.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use risingwave_common::types::StructType;
    use serde_json::json;

    use super::*;

    fn convert(type_expected: &DataType, value: serde_json::Value) -> AccessResult {
        bson_to_datum(type_expected, parse_extjson(value)?)
    }

    #[test]
    fn test_datetime() {
        let expected = chrono::NaiveDate::from_ymd_opt(1990, 1, 1).unwrap();
        for value in [
            json!({"$date": {"$numberLong": "631152000000"}}),
            json!({"$date": "1990-01-01T00:00:00Z"}),
            json!({"$timestamp": {"t": 631152000, "i": 0}}),
        ] {
            assert_eq!(
                convert(&DataType::Date, value.clone()).unwrap(),
                Some(ScalarImpl::Date(expected.into()))
            );
            let midnight = expected.and_hms_opt(0, 0, 0).unwrap();
            assert_eq!(
                convert(&DataType::Timestamp, value.clone()).unwrap(),
                Some(ScalarImpl::Timestamp(midnight.into()))
            );
            assert_eq!(
                convert(&DataType::Timestamptz, value).unwrap(),
                Some(ScalarImpl::Timestamptz(midnight.and_utc().into()))
            );
        }
        assert_eq!(convert(&DataType::Date, json!(null)).unwrap(), None);

        let out_of_range = json!({"$date": {"$numberLong": i64::MAX.to_string()}});
        convert(&DataType::Timestamptz, out_of_range).unwrap_err();
    }

    #[test]
    fn test_number() {
        assert_eq!(
            convert(&DataType::Int16, json!({"$numberInt": "32767"})).unwrap(),
            Some(ScalarImpl::Int16(i16::MAX))
        );
        convert(&DataType::Int16, json!({"$numberInt": "32768"})).unwrap_err();
        convert(&DataType::Int32, json!({"$numberLong": "1"})).unwrap_err();
        assert_eq!(
            convert(
                &DataType::Decimal,
                json!({"$numberDecimal": "0.12345678901234567"})
            )
            .unwrap(),
            Some(ScalarImpl::Decimal("0.12345678901234567".parse().unwrap()))
        );
    }

    #[test]
    fn test_nested_object_id_and_unsupported_type() {
        let oid = "65bc9fb6c485f419a7a877fe";
        let struct_type = StructType::new([("_id", DataType::Varchar)]);
        assert_eq!(
            convert(&struct_type.into(), json!({"_id": {"$oid": oid}})).unwrap(),
            Some(ScalarImpl::Struct(StructValue::new(vec![Some(
                ScalarImpl::Utf8(oid.into())
            )])))
        );
        convert(&DataType::Time, json!({"$date": "1990-01-01T00:00:00Z"})).unwrap_err();
    }
}
