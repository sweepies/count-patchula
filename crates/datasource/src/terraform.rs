//! A Terraform registry on a host other than the public one, found as
//! Terraform finds it: the host's `.well-known/terraform.json` names the
//! base of its provider and module registry APIs, which answer as the
//! public registry does.
use super::*;
use patchula_http::{CacheError, Derived, conditional};

/// The services a Terraform host's discovery document names: the base of
/// its provider and module registry APIs, as written.
#[derive(Serialize, Deserialize)]
struct Services {
    providers: Option<String>,
    modules: Option<String>,
}
fn services(body: &mut dyn std::io::Read) -> std::result::Result<Vec<u8>, CacheError> {
    #[derive(Deserialize)]
    struct Document {
        #[serde(rename = "providers.v1")]
        providers: Option<Value>,
        #[serde(rename = "modules.v1")]
        modules: Option<Value>,
    }
    let doc: Document = conditional::json_document(body).map_err(|_| CacheError::Document)?;
    // A service that is not a string is one Terraform cannot use either.
    let text = |value: Option<Value>| value.and_then(|v| v.as_str().map(str::to_owned));
    serde_json::to_vec(&Services {
        providers: text(doc.providers),
        modules: text(doc.modules),
    })
    .map_err(|_| CacheError::Document)
}
pub(crate) const TERRAFORM_SERVICES: Derived<CacheError> =
    Derived::new("terraform-services", 1, services);

impl Client {
    /// A provider's (`namespace/type`) or module's (`namespace/name/system`)
    /// versions from the Terraform registry on the host `registry` names
    /// (`https://host[:port]`).
    pub(super) async fn terraform_registry(
        &self,
        registry: &str,
        package: &str,
    ) -> Result<Catalog> {
        let parts: Vec<_> = package.split('/').collect();
        if !matches!(parts.len(), 2 | 3)
            || parts.iter().any(|v| {
                v.is_empty()
                    || !v
                        .bytes()
                        .all(|c| c.is_ascii_alphanumeric() || b"_-".contains(&c))
            })
        {
            return Err(Error::Invalid);
        }
        let service = if parts.len() == 2 {
            "providers.v1"
        } else {
            "modules.v1"
        };
        let base = self.terraform_service(registry, service).await?;
        let response = self
            .http
            .get_derived(
                &format!("{base}{package}/versions"),
                "application/json",
                &registries::TERRAFORM_CATALOG,
            )
            .await?;
        Ok(serde_json::from_slice(&response.body)?)
    }
    /// The base URL, ending in `/`, of `service` on the Terraform host
    /// `registry` names, from its discovery document. A relative base is
    /// resolved against the document's URL, as Terraform does; the result
    /// must be https.
    async fn terraform_service(&self, registry: &str, service: &str) -> Result<String> {
        let refused = |why: &str| {
            Error::Registry(format!(
                "cannot look up a Terraform {service} service on {registry}: {why}"
            ))
        };
        let host = reqwest::Url::parse(registry)
            .ok()
            .filter(|url| url.path().trim_end_matches('/').is_empty())
            .and_then(|url| {
                let host = url.host_str()?.to_ascii_lowercase();
                Some(match url.port() {
                    Some(port) => format!("{host}:{port}"),
                    None => host,
                })
            })
            .ok_or_else(|| refused("a Terraform registry is a host"))?;
        let discovery = format!("https://{host}/.well-known/terraform.json");
        let services: Services = serde_json::from_slice(
            &self
                .http
                .get_derived(&discovery, "application/json", &TERRAFORM_SERVICES)
                .await?
                .body,
        )?;
        let named = match service {
            "providers.v1" => services.providers,
            _ => services.modules,
        }
        .ok_or_else(|| refused("its discovery document does not name it"))?;
        let base = reqwest::Url::parse(&discovery)
            .and_then(|discovery| discovery.join(&named))
            .map_err(|_| refused("its discovery document names no URL for it"))?;
        let base = base.as_str();
        if patchula_http::url_prefix(base).is_none() {
            return Err(refused("its discovery document names no https URL for it"));
        }
        Ok(if base.ends_with('/') {
            base.to_owned()
        } else {
            format!("{base}/")
        })
    }
}
