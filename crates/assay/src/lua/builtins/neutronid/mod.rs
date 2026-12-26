use mlua::{Lua, Table, UserData, UserDataMethods, Value};
use serde_json::Value as JsonValue;

use crate::neutronid::{self, NeutronIdClient};

use super::json::{json_value_to_lua, lua_table_to_json};

struct NeutronIdHandle {
    client: NeutronIdClient,
}

fn runtime(error: impl std::fmt::Display) -> mlua::Error {
    mlua::Error::runtime(error.to_string())
}

fn to_lua(lua: &Lua, result: Result<JsonValue, String>) -> mlua::Result<Value> {
    match result {
        Ok(value) => json_value_to_lua(lua, &value),
        Err(message) => Err(runtime(message)),
    }
}

fn opt_string(opts: &Table, field: &str) -> mlua::Result<Option<String>> {
    opts.get(field)
}

pub fn register_neutronid(lua: &Lua, http: reqwest::Client) -> mlua::Result<()> {
    let neutronid = lua.create_table()?;

    neutronid.set(
        "keygen",
        lua.create_function(|lua, ()| {
            let kp = neutronid::keygen();
            let out = lua.create_table()?;
            out.set("private_key", kp.private_key)?;
            out.set("public_key", kp.public_key)?;
            Ok(out)
        })?,
    )?;

    neutronid.set(
        "sign",
        lua.create_function(|_, (private_key, statement): (String, String)| {
            neutronid::sign_statement(&private_key, &statement).map_err(runtime)
        })?,
    )?;

    neutronid.set(
        "token_statement",
        lua.create_function(|_, (did, exp): (String, Option<i64>)| {
            Ok(neutronid::token_statement(
                &did,
                exp.unwrap_or_else(|| neutronid::now_secs() + neutronid::STATEMENT_TTL_SECS),
            ))
        })?,
    )?;

    neutronid.set(
        "card_jws",
        lua.create_function(
            |lua, (card_json, kid, private_key): (String, String, String)| {
                let card: serde_json::Value = serde_json::from_str(&card_json)
                    .map_err(|e| mlua::Error::runtime(format!("card is not JSON: {e}")))?;
                let (protected, signature) =
                    neutronid::card_jws(&card, &kid, &private_key).map_err(mlua::Error::runtime)?;
                let out = lua.create_table()?;
                out.set("protected", protected)?;
                out.set("signature", signature)?;
                Ok(out)
            },
        )?,
    )?;

    let client_fn = lua.create_function(move |lua, opts: Option<Table>| {
        let url = match opts
            .as_ref()
            .and_then(|t| t.get::<Option<String>>("url").ok().flatten())
        {
            Some(u) => u,
            None => Some("ASSAY_ENGINE_URL")
                .filter(|name| crate::lua::policy::env_visible(lua, name))
                .and_then(|name| std::env::var(name).ok())
                .unwrap_or_else(|| "http://127.0.0.1:8080".to_string()),
        };
        let mut client = NeutronIdClient::new(url).with_http_client(http.clone());
        if let Some(opts) = opts.as_ref() {
            if let Some(publisher) = opt_string(opts, "publisher_url")? {
                client = client.with_publisher_url(publisher);
            }
            if let Some(token) = opt_string(opts, "token")? {
                client = client.with_bearer(token);
            }
            if let Some(sid) = opt_string(opts, "session_cookie")? {
                client = client.with_session_cookie(sid);
            }
        }
        lua.create_userdata(NeutronIdHandle { client })
    })?;
    neutronid.set("client", client_fn)?;

    lua.globals().set("neutronid", neutronid)?;
    Ok(())
}

impl UserData for NeutronIdHandle {
    fn add_methods<M: UserDataMethods<Self>>(methods: &mut M) {
        add_blueprint_instance_methods(methods);
        add_service_methods(methods);
        add_proof_methods(methods);
    }
}

fn add_blueprint_instance_methods<M: UserDataMethods<NeutronIdHandle>>(methods: &mut M) {
    methods.add_async_method("create_blueprint", |lua, this, body: Table| {
        let client = this.client.clone();
        async move {
            let body = lua_table_to_json(&body).map_err(runtime)?;
            to_lua(&lua, client.create_blueprint(&body).await)
        }
    });
    methods.add_async_method("list_blueprints", |lua, this, ()| {
        let client = this.client.clone();
        async move { to_lua(&lua, client.list_blueprints().await) }
    });
    methods.add_async_method("get_blueprint", |lua, this, id: String| {
        let client = this.client.clone();
        async move { to_lua(&lua, client.get_blueprint(&id).await) }
    });
    methods.add_async_method(
        "stamp_instance",
        |lua, this, (bp, name, pubkey): (String, String, String)| {
            let client = this.client.clone();
            async move { to_lua(&lua, client.stamp_instance(&bp, &name, &pubkey).await) }
        },
    );
    methods.add_async_method(
        "register_instance",
        |lua, this, (bp, name, pubkey): (String, String, String)| {
            let client = this.client.clone();
            async move { to_lua(&lua, client.stamp_instance(&bp, &name, &pubkey).await) }
        },
    );
    methods.add_async_method("list_instances", |lua, this, ()| {
        let client = this.client.clone();
        async move { to_lua(&lua, client.list_instances().await) }
    });
    methods.add_async_method("get_instance", |lua, this, id: String| {
        let client = this.client.clone();
        async move { to_lua(&lua, client.get_instance(&id).await) }
    });
    methods.add_async_method("rotate_key", |lua, this, (id, pubkey): (String, String)| {
        let client = this.client.clone();
        async move { to_lua(&lua, client.rotate_key(&id, &pubkey).await) }
    });
    methods.add_async_method("set_status", |lua, this, (id, status): (String, String)| {
        let client = this.client.clone();
        async move { to_lua(&lua, client.set_status(&id, &status).await) }
    });
    methods.add_async_method("recovery_bundle", |lua, this, id: String| {
        let client = this.client.clone();
        async move { to_lua(&lua, client.recovery_bundle(&id).await) }
    });
}

fn add_service_methods<M: UserDataMethods<NeutronIdHandle>>(methods: &mut M) {
    methods.add_async_method(
        "install_service",
        |lua, this, (tenant, slug, opts): (String, String, Option<Table>)| {
            let client = this.client.clone();
            async move {
                let mut plan: Option<String> = None;
                let mut limits: Option<JsonValue> = None;
                let mut billing_ref: Option<String> = None;
                if let Some(opts) = opts.as_ref() {
                    plan = opts.get("plan")?;
                    billing_ref = opts.get("billing_ref")?;
                    if let Ok(Some(t)) = opts.get::<Option<Table>>("limits") {
                        limits = Some(lua_table_to_json(&t).map_err(runtime)?);
                    }
                }
                to_lua(
                    &lua,
                    client
                        .install_service(
                            &tenant,
                            &slug,
                            plan.as_deref(),
                            limits,
                            billing_ref.as_deref(),
                        )
                        .await,
                )
            }
        },
    );
    methods.add_async_method(
        "entitlements",
        |lua, this, (tenant, slug, sub): (String, String, Option<String>)| {
            let client = this.client.clone();
            async move {
                to_lua(
                    &lua,
                    client.entitlements(&tenant, &slug, sub.as_deref()).await,
                )
            }
        },
    );
    methods.add_async_method("subscriptions", |lua, this, ()| {
        let client = this.client.clone();
        async move { to_lua(&lua, client.subscriptions().await) }
    });
    methods.add_async_method("revoke_subscription", |lua, this, id: String| {
        let client = this.client.clone();
        async move { to_lua(&lua, client.revoke_subscription(&id).await) }
    });
}

fn add_proof_methods<M: UserDataMethods<NeutronIdHandle>>(methods: &mut M) {
    methods.add_async_method(
        "exchange_token",
        |lua, this, (did, privkey): (String, String)| {
            let client = this.client.clone();
            async move { to_lua(&lua, client.exchange_token(&did, &privkey).await) }
        },
    );
    methods.add_async_method(
        "fetch_did",
        |lua, this, (tenant, slug): (String, String)| {
            let client = this.client.clone();
            async move {
                match client.fetch_did(&tenant, &slug).await {
                    Ok(text) => Ok(Value::String(lua.create_string(text)?)),
                    Err(message) => Err(runtime(message)),
                }
            }
        },
    );
    methods.add_async_method(
        "fetch_card",
        |lua, this, (tenant, slug): (String, String)| {
            let client = this.client.clone();
            async move {
                match client.fetch_card(&tenant, &slug).await {
                    Ok(text) => Ok(Value::String(lua.create_string(text)?)),
                    Err(message) => Err(runtime(message)),
                }
            }
        },
    );
    methods.add_async_method(
        "sign_card",
        |lua, this, (did, privkey, tenant, slug): (String, String, String, String)| {
            let client = this.client.clone();
            async move { to_lua(&lua, client.sign_card(&did, &privkey, &tenant, &slug).await) }
        },
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sync_surface_keygen_sign_and_statements() {
        let lua = Lua::new();
        register_neutronid(&lua, reqwest::Client::new()).unwrap();
        let kp: Table = lua.load("return neutronid.keygen()").eval().unwrap();
        let pubkey: String = kp.get("public_key").unwrap();
        assert_eq!(pubkey.len(), 43);
        let stmt: String = lua
            .load("return neutronid.token_statement('did:x', 42)")
            .eval()
            .unwrap();
        assert_eq!(stmt, "neutronid-token-exchange/v1\ndid:x\n42");
        let privkey: String = kp.get("private_key").unwrap();
        lua.globals().set("priv", privkey).unwrap();
        lua.globals().set("stmt", stmt).unwrap();
        let sig: String = lua
            .load("return neutronid.sign(priv, stmt)")
            .eval()
            .unwrap();
        assert_eq!(sig.len(), 86);
        let _: Value = lua
            .load("return neutronid.client({ url = 'http://127.0.0.1:9', token = 't' })")
            .eval()
            .unwrap();
    }

    #[test]
    fn client_handle_exposes_async_methods() {
        let lua = Lua::new();
        register_neutronid(&lua, reqwest::Client::new()).unwrap();
        let kind: String = lua
            .load(
                "local c = neutronid.client({ url = 'http://127.0.0.1:9' }) \
                 return type(c.list_blueprints) .. ',' .. type(c.sign_card)",
            )
            .eval()
            .unwrap();
        assert_eq!(kind, "function,function");
    }
}
