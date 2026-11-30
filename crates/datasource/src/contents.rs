//! Files read from a public GitHub repository at a tag, for facts a
//! repository records in its tree rather than its releases.
use super::*;
use serde_json::json;

impl Client {
    /// The text of each of `paths` in the public `repository` at `reference`,
    /// from one query; a path the reference doesn't hold is left out.
    pub async fn texts_at(
        &self,
        repository: &str,
        reference: &str,
        paths: &[String],
    ) -> Result<BTreeMap<String, String>> {
        if paths.is_empty() {
            return Ok(BTreeMap::new());
        }
        let (owner, name) = repository.split_once('/').ok_or(Error::Invalid)?;
        let mut variables = serde_json::Map::from_iter([
            ("owner".to_owned(), json!(owner)),
            ("name".to_owned(), json!(name)),
        ]);
        let mut declarations = vec!["$owner:String!,$name:String!".to_owned()];
        let mut fields = Vec::new();
        for (i, path) in paths.iter().enumerate() {
            declarations.push(format!("$e{i}:String!"));
            variables.insert(format!("e{i}"), json!(format!("{reference}:{path}")));
            fields.push(format!(
                "f{i}:object(expression:$e{i}){{... on Blob{{text}}}}"
            ));
        }
        let query = format!(
            "query({}){{repository(owner:$owner,name:$name){{{}}}}}",
            declarations.join(","),
            fields.join(" ")
        );
        let data = self
            .github
            .graphql::<Value>(&query, Value::Object(variables))
            .await?;
        Ok(paths
            .iter()
            .enumerate()
            .filter_map(|(i, path)| {
                let text = data["repository"][format!("f{i}")]["text"].as_str()?;
                Some((path.clone(), text.to_owned()))
            })
            .collect())
    }
}
