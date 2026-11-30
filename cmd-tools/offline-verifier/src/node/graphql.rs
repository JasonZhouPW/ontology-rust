// Use the same SDL as the Go listener so aliases, fragments, scalar names
// and nullability remain part of the public contract.
use super::{api, projection, store::Store, NodeResult};
use async_graphql::{
    dynamic::{
        Enum, Field, FieldFuture, FieldValue, InputValue, Interface, InterfaceField, Object,
        ResolverContext, Scalar, Schema, TypeRef,
    },
    parser::{
        parse_schema,
        types::{BaseType, Type, TypeKind, TypeSystemDefinition},
    },
    Error, Name, Request, Value as Gql,
};
use serde_json::{json, Value};
use std::sync::atomic::{AtomicUsize, Ordering};

pub(super) struct Api(Schema);

fn type_ref(t: &Type) -> TypeRef {
    let base = match &t.base {
        BaseType::Named(n) => TypeRef::named(n.as_str()),
        BaseType::List(l) => TypeRef::List(Box::new(type_ref(l))),
    };
    if t.nullable {
        base
    } else {
        TypeRef::NonNull(Box::new(base))
    }
}

fn charge(budget: &AtomicUsize, n: usize) -> async_graphql::Result<()> {
    budget
        .fetch_update(Ordering::Relaxed, Ordering::Relaxed, |b| b.checked_sub(n))
        .map(|_| ())
        .map_err(|_| Error::new("query exceeds ledger or result budget"))
}

fn root_field(ctx: &ResolverContext<'_>, name: &str) -> async_graphql::Result<FieldValue<'static>> {
    let store = ctx.data_unchecked::<Store>();
    let height =
        || -> async_graphql::Result<u32> { Ok(ctx.args.try_get("height")?.u64()?.try_into()?) };
    let hash = || -> async_graphql::Result<&str> {
        let id = ctx.args.try_get("hash")?.string()?;
        let id = id.strip_prefix("0x").unwrap_or(id);
        if !api::valid_id(id) {
            return Err("invalid H256".into());
        }
        Ok(id)
    };
    if name == "getBlockHash" {
        return Ok(FieldValue::value(
            store
                .block_hash(height()?)?
                .unwrap_or_else(|| "0".repeat(64)),
        ));
    }
    // Bound materialized roots per operation, including queries using aliases.
    let budget = ctx.data_unchecked::<AtomicUsize>();
    let data = match name {
        "getBlockByHash" | "getBlockByHeight" => {
            let h = if name == "getBlockByHash" {
                store.block_height(hash()?)?.ok_or("unknown block")?
            } else {
                height()?
            };
            let raw = store.block(h)?.ok_or("unknown block")?;
            charge(budget, raw.len())?;
            projection::block(&raw, false)?
        }
        "getTx" => {
            let (h, raw) = store
                .transaction_at(hash()?)?
                .ok_or("unknown transaction")?;
            charge(budget, raw.len())?;
            projection::transaction(&raw, h)?
        }
        "getBalance" => {
            let owner = projection::base58_address(ctx.args.try_get("addr")?.string()?)
                .ok_or("invalid Address")?;
            let (height, ont, ong) = store
                .token_balances(owner, false)?
                .ok_or("native token execution state unavailable")?;
            json!({"Ont":ont.to_string(),"Ong":ong.to_string(),"Height":height})
        }
        _ => return Err("unimplemented query field".into()),
    };
    Ok(FieldValue::owned_any(data))
}

fn child<'a>(v: &'a Value, budget: &AtomicUsize) -> async_graphql::Result<FieldValue<'a>> {
    charge(
        budget,
        match v {
            Value::String(s) => s.len(),
            Value::Array(a) => a.len() * std::mem::size_of::<FieldValue>(),
            _ => 16,
        },
    )?;
    match v {
        Value::Object(_) => Ok(FieldValue::borrowed_any(v)),
        Value::Array(a) => Ok(FieldValue::list(
            a.iter()
                .map(|v| child(v, budget))
                .collect::<async_graphql::Result<Vec<_>>>()?,
        )),
        _ => Ok(FieldValue::value(Gql::from_json(v.clone())?)),
    }
}
fn field<'a>(
    ctx: ResolverContext<'a>,
    name: &str,
    key: &str,
) -> async_graphql::Result<FieldValue<'a>> {
    let p = ctx.parent_value.try_downcast_ref::<Value>()?;
    let body = &p["Payload"];
    match name {
        "payload" => {
            let ty = match p["TxType"].as_u64() {
                Some(0xd0) => "DeployCode",
                Some(0xd1 | 0xd2) => "InvokeCode",
                _ => return Err("unsupported GraphQL transaction type".into()),
            };
            Ok(FieldValue::borrowed_any(body).with_type(ty))
        }
        "txType" => {
            let ty = match p["TxType"].as_u64() {
                Some(0xd0) if body["VmType"] == 3 => "DEPLOY_WASM",
                Some(0xd0) => "DEPLOY_NEO",
                Some(0xd1) => "INVOKE_NEO",
                Some(0xd2) => "INVOKE_WASM",
                _ => return Err("unsupported GraphQL transaction type".into()),
            };
            Ok(FieldValue::value(Gql::Enum(Name::new(ty))))
        }
        "vmType" => Ok(FieldValue::value(if p["VmType"] == 3 {
            "Wasm"
        } else {
            "Neo"
        })),
        "consensusData" => Ok(FieldValue::value(p[key].to_string())),
        "gasLimit" | "gasPrice" => Ok(FieldValue::value(
            p[key].as_u64().ok_or("missing gas field")? as u32,
        )),
        "sigData" if p[key].is_null() => Ok(FieldValue::list(Vec::<FieldValue>::new())),
        _ => child(&p[key], ctx.data_unchecked::<AtomicUsize>()),
    }
}
impl Api {
    pub fn new(store: Store) -> NodeResult<Self> {
        let doc = parse_schema(include_str!("schema.graphql"))?;
        let mut builder = Schema::build("Query", None, None)
            .limit_depth(16)
            .limit_complexity(128)
            .data(store);
        for def in doc.definitions {
            let TypeSystemDefinition::Type(def) = def else {
                continue;
            };
            let name = def.node.name.node.as_str();
            builder = match def.node.kind {
                TypeKind::Scalar => builder.register(Scalar::new(name)),
                TypeKind::Enum(e) => {
                    builder.register(e.values.into_iter().fold(Enum::new(name), |e, v| {
                        e.item(v.node.value.node.to_string())
                    }))
                }
                TypeKind::Interface(i) => {
                    builder.register(i.fields.into_iter().fold(Interface::new(name), |i, f| {
                        i.field(InterfaceField::new(
                            f.node.name.node.to_string(),
                            type_ref(&f.node.ty.node),
                        ))
                    }))
                }
                TypeKind::Object(o) => {
                    let mut obj = Object::new(name);
                    for interface in o.implements {
                        obj = obj.implement(interface.node.to_string());
                    }
                    for f in o.fields {
                        let n = f.node.name.node.to_string();
                        let key = match n.as_str() {
                            "prevHash" => "PrevBlockHash".into(),
                            "txsRoot" => "TransactionsRoot".into(),
                            "version" if name == "DeployCode" => "CodeVersion".into(),
                            "desc" => "Description".into(),
                            _ => n[..1].to_ascii_uppercase() + &n[1..],
                        };
                        let root = name == "Query";
                        let mut field_def =
                            Field::new(n.clone(), type_ref(&f.node.ty.node), move |ctx| {
                                let result = if root {
                                    root_field(&ctx, &n)
                                } else {
                                    field(ctx, &n, &key)
                                };
                                FieldFuture::new(async move { result.map(Some) })
                            });
                        for a in f.node.arguments {
                            field_def = field_def.argument(InputValue::new(
                                a.node.name.node.to_string(),
                                type_ref(&a.node.ty.node),
                            ));
                        }
                        obj = obj.field(field_def);
                    }
                    builder.register(obj)
                }
                _ => return Err("unsupported Go GraphQL schema definition".into()),
            }
        }
        Ok(Self(builder.finish()?))
    }
    pub fn execute(&self, body: &[u8]) -> NodeResult<Value> {
        let request: Request = match serde_json::from_slice(body) {
            Ok(v) => v,
            Err(e) => return Ok(json!({"errors":[{"message":e.to_string()}]})),
        };
        let response = futures_lite::future::block_on(
            self.0
                .execute(request.data(AtomicUsize::new(4 * crate::MAX_INPUT))),
        );
        Ok(serde_json::to_value(response)?)
    }
}
