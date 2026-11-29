//! REST and MCP share each route declaration. The CLI decides how to serve MCP;
//! this module only describes the HTTP operations and their typed extractors.
use axum::{
    extract::{Path, Query, State},
    Extension, Json,
};
use schemars::{generate::SchemaSettings, JsonSchema};
use serde_json::Value;
use std::future::Future;

#[derive(Default)]
pub struct Arguments {
    pub path: Option<Value>,
    pub query: Option<Value>,
    pub body: Option<Value>,
}

pub struct Operation {
    pub method: &'static str,
    pub path: &'static str,
    pub handler: &'static str,
    pub module: &'static str,
    pub policy: Exposure,
}

pub enum Exposure {
    Read(Arguments),
    /// Full-history or anchored export; use a larger, still bounded response budget.
    LargeRead(Arguments),
    /// May enqueue an auxiliary computation without changing chain state.
    Calculation(&'static str, Arguments),
    /// The original three MCP tools retain their v1 names and argument shapes.
    Legacy(&'static str, Arguments),
    /// The legacy tool filters the response; also generate a full-result tool.
    LegacyProjection(&'static str, Arguments),
    RestOnly(&'static str),
}

fn schema<T: JsonSchema>() -> Value {
    let mut settings = SchemaSettings::draft2020_12();
    settings.inline_subschemas = true;
    let mut schema = settings
        .into_generator()
        .into_root_schema_for::<T>()
        .to_value();
    if let Some(object) = schema.as_object_mut() {
        object.remove("$schema");
        object.remove("title");
    }
    schema
}

trait Extractor {
    fn describe(_: &mut Arguments) {}
}

impl<T> Extractor for State<T> {}
impl<T> Extractor for Extension<T> {}
impl<T> Extractor for Option<Extension<T>> {}
impl<T: JsonSchema> Extractor for Path<T> {
    fn describe(args: &mut Arguments) {
        args.path = Some(schema::<T>());
    }
}
impl<T: JsonSchema> Extractor for Query<T> {
    fn describe(args: &mut Arguments) {
        args.query = Some(schema::<T>());
    }
}
impl<T: JsonSchema> Extractor for Json<T> {
    fn describe(args: &mut Arguments) {
        args.body = Some(schema::<T>());
    }
}

trait DescribeHandler<Args> {
    fn describe() -> Arguments;
}

macro_rules! describe_handler {
    ($($arg:ident),+) => {
        impl<F, Fut, $($arg),+> DescribeHandler<($($arg,)+)> for F
        where
            F: Fn($($arg),+) -> Fut,
            Fut: Future,
            $($arg: Extractor),+
        {
            fn describe() -> Arguments {
                let mut result = Arguments::default();
                $($arg::describe(&mut result);)+
                result
            }
        }
    };
}

describe_handler!(A);
describe_handler!(A, B);
describe_handler!(A, B, C);
describe_handler!(A, B, C, D);

#[allow(private_bounds)] // Called by route modules; inference never names this trait.
pub(super) fn arguments<F, Args>(_: F) -> Arguments
where
    F: DescribeHandler<Args>,
{
    F::describe()
}
