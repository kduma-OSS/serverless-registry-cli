//! `Chart.yaml` and what `helm push` makes of it: the JSON of Helm's `chart.Metadata` and
//! the annotations of the manifest.

use std::collections::BTreeMap;

use serde::Serialize;
use serde_json::Value;
use sreg_core::Error;
use yaml_rust2::{Yaml, YamlLoader};

use super::is_file_name;

/// The metadata of a chart with its fields in the order of Helm.
#[derive(Debug, Default, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct Metadata {
    #[serde(skip_serializing_if = "String::is_empty")]
    pub(super) name: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    home: String,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    sources: Vec<String>,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub(super) version: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    description: String,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    keywords: Vec<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    maintainers: Vec<Maintainer>,
    #[serde(skip_serializing_if = "String::is_empty")]
    icon: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    api_version: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    condition: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    tags: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    app_version: String,
    #[serde(skip_serializing_if = "is_false")]
    deprecated: bool,
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    annotations: BTreeMap<String, String>,
    #[serde(skip_serializing_if = "String::is_empty")]
    kube_version: String,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub(super) dependencies: Vec<Dependency>,
    #[serde(rename = "type", skip_serializing_if = "String::is_empty")]
    kind: String,
}

#[derive(Debug, Default, PartialEq, Serialize)]
struct Maintainer {
    #[serde(skip_serializing_if = "String::is_empty")]
    name: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    email: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    url: String,
}

#[derive(Debug, Default, PartialEq, Serialize)]
pub(super) struct Dependency {
    pub(super) name: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    version: String,
    repository: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    condition: String,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    tags: Vec<String>,
    #[serde(skip_serializing_if = "is_false")]
    enabled: bool,
    #[serde(rename = "import-values", skip_serializing_if = "Vec::is_empty")]
    import_values: Vec<Value>,
    #[serde(skip_serializing_if = "String::is_empty")]
    alias: String,
}

fn is_false(value: &bool) -> bool {
    !value
}

fn invalid(message: String) -> Error {
    Error::InvalidInput(message)
}

/// A mapping of a YAML file; `at` names it in messages.
struct Fields<'a> {
    yaml: &'a Yaml,
    at: String,
}

impl<'a> Fields<'a> {
    fn new(yaml: &'a Yaml, at: String) -> Result<Self, Error> {
        match yaml {
            Yaml::Hash(_) => Ok(Fields { yaml, at }),
            _ => Err(invalid(format!("{at} is not a mapping"))),
        }
    }

    fn get(&self, key: &str) -> &'a Yaml {
        &self.yaml[key]
    }

    fn at(&self, key: &str) -> String {
        format!("{}: `{key}`", self.at)
    }

    fn text(&self, key: &str) -> Result<String, Error> {
        text(self.get(key)).ok_or_else(|| invalid(format!("{} is not a text", self.at(key))))
    }

    /// Like [`text`](Self::text), cleaned as Helm does.
    fn clean(&self, key: &str) -> Result<String, Error> {
        self.text(key).map(|text| sanitise(&text))
    }

    fn flag(&self, key: &str) -> Result<bool, Error> {
        match self.get(key) {
            Yaml::Null | Yaml::BadValue => Ok(false),
            Yaml::Boolean(value) => Ok(*value),
            // YAML 1.1, which Helm reads.
            Yaml::String(value) if matches!(&*value.to_lowercase(), "yes" | "on") => Ok(true),
            Yaml::String(value) if matches!(&*value.to_lowercase(), "no" | "off") => Ok(false),
            _ => Err(invalid(format!("{} is not true or false", self.at(key)))),
        }
    }

    fn list(&self, key: &str) -> Result<&'a [Yaml], Error> {
        match self.get(key) {
            Yaml::Null | Yaml::BadValue => Ok(&[]),
            Yaml::Array(items) => Ok(items),
            _ => Err(invalid(format!("{} is not a list", self.at(key)))),
        }
    }

    fn texts(&self, key: &str) -> Result<Vec<String>, Error> {
        self.list(key)?
            .iter()
            .map(|item| text(item).map(|text| sanitise(&text)))
            .collect::<Option<_>>()
            .ok_or_else(|| invalid(format!("{} is not a list of texts", self.at(key))))
    }

    fn mappings(&self, key: &str) -> Result<Vec<Fields<'a>>, Error> {
        let items = self.list(key)?.iter().enumerate();
        items
            .map(|(i, item)| Fields::new(item, format!("{}[{i}]", self.at(key))))
            .collect()
    }
}

/// A scalar as text, converted as Helm converts an unquoted number or boolean:
/// `appVersion: 1.10` is `1.1`. A missing one is empty.
fn text(yaml: &Yaml) -> Option<String> {
    match yaml {
        Yaml::Null | Yaml::BadValue => Some(String::new()),
        Yaml::String(text) => Some(text.clone()),
        Yaml::Integer(number) => Some(number.to_string()),
        Yaml::Boolean(value) => Some(value.to_string()),
        Yaml::Real(number) => Some(
            yaml.as_f64()
                .filter(|value| value.is_finite())
                .map_or_else(|| number.clone(), |value| value.to_string()),
        ),
        _ => None,
    }
}

/// White space becomes a space, and what cannot be printed is dropped.
fn sanitise(text: &str) -> String {
    let invisible = |c: &char| {
        c.is_control()
            || matches!(*c,
                '\u{ad}' | '\u{600}'..='\u{605}' | '\u{61c}' | '\u{6dd}' | '\u{70f}'
                | '\u{180e}' | '\u{200b}'..='\u{200f}' | '\u{202a}'..='\u{202e}'
                | '\u{2060}'..='\u{206f}' | '\u{e000}'..='\u{f8ff}' | '\u{feff}'
                | '\u{fff9}'..='\u{fffb}' | '\u{e0000}'..='\u{10ffff}')
    };
    text.chars()
        .map(|c| if c.is_whitespace() { ' ' } else { c })
        .filter(|c| !invisible(c))
        .collect()
}

/// Any YAML value as JSON, with the keys of mappings sorted.
fn json(yaml: &Yaml) -> Option<Value> {
    Some(match yaml {
        Yaml::Null => Value::Null,
        Yaml::Boolean(value) => (*value).into(),
        Yaml::Integer(number) => (*number).into(),
        Yaml::Real(_) => yaml.as_f64()?.into(),
        Yaml::String(text) => text.as_str().into(),
        Yaml::Array(items) => Value::Array(items.iter().map(json).collect::<Option<_>>()?),
        Yaml::Hash(entries) => {
            let sorted: BTreeMap<String, Value> = entries
                .iter()
                .map(|(key, value)| Some((text(key)?, json(value)?)))
                .collect::<Option<_>>()?;
            Value::Object(sorted.into_iter().collect())
        }
        _ => return None,
    })
}

fn load(yaml: &str, file: &str) -> Result<Yaml, Error> {
    let documents = YamlLoader::load_from_str(yaml)
        .map_err(|err| invalid(format!("{file} is not valid YAML: {err}")))?;
    Ok(documents.into_iter().next().unwrap_or(Yaml::Null))
}

fn dependencies(fields: &Fields) -> Result<Vec<Dependency>, Error> {
    let mut dependencies: Vec<Dependency> = Vec::new();
    for entry in fields.mappings("dependencies")? {
        let import_values = entry.list("import-values")?.iter().map(json);
        let dependency = Dependency {
            name: entry.clean("name")?,
            version: entry.clean("version")?,
            repository: entry.clean("repository")?,
            condition: entry.clean("condition")?,
            tags: entry.texts("tags")?,
            enabled: entry.flag("enabled")?,
            import_values: import_values
                .collect::<Option<_>>()
                .ok_or_else(|| invalid(format!("{} is invalid", entry.at("import-values"))))?,
            alias: entry.text("alias")?,
        };
        dependencies.push(dependency);
    }
    Ok(dependencies)
}

impl Metadata {
    /// Reads `Chart.yaml` and, for a chart that has one, `requirements.yaml`, with the
    /// checks of Helm on what ends up in the registry.
    pub(super) fn parse(chart: &str, requirements: Option<&str>) -> Result<Self, Error> {
        let yaml = load(chart, "Chart.yaml")?;
        let fields = Fields::new(&yaml, "Chart.yaml".into())?;
        let mut metadata = Metadata {
            name: fields.clean("name")?,
            home: fields.clean("home")?,
            sources: fields.texts("sources")?,
            version: fields.text("version")?,
            description: fields.clean("description")?,
            keywords: fields.texts("keywords")?,
            maintainers: fields
                .mappings("maintainers")?
                .iter()
                .map(|maintainer| {
                    Ok(Maintainer {
                        name: maintainer.clean("name")?,
                        email: maintainer.clean("email")?,
                        url: maintainer.clean("url")?,
                    })
                })
                .collect::<Result<_, Error>>()?,
            icon: fields.clean("icon")?,
            api_version: fields.text("apiVersion")?,
            condition: fields.clean("condition")?,
            tags: fields.clean("tags")?,
            app_version: fields.clean("appVersion")?,
            deprecated: fields.flag("deprecated")?,
            annotations: annotations(&fields)?,
            kube_version: fields.clean("kubeVersion")?,
            dependencies: dependencies(&fields)?,
            kind: fields.text("type")?,
        };
        if metadata.api_version.is_empty() {
            metadata.api_version = "v1".into();
        }
        if let Some(requirements) = requirements {
            let yaml = load(requirements, "requirements.yaml")?;
            if matches!(yaml["dependencies"], Yaml::Array(_)) {
                let fields = Fields::new(&yaml, "requirements.yaml".into())?;
                metadata.dependencies = dependencies(&fields)?;
            }
        }

        if !is_file_name(&metadata.name) {
            return Err(invalid(format!(
                "Chart.yaml: `{}` is not a valid `name`",
                metadata.name
            )));
        }
        if metadata.version.is_empty() {
            return Err(invalid("Chart.yaml has no `version`".into()));
        }
        if !matches!(&*metadata.kind, "" | "application" | "library") {
            return Err(invalid(
                "Chart.yaml: `type` must be `application` or `library`".into(),
            ));
        }
        Ok(metadata)
    }

    /// The annotations of the manifest; `created` is a time in RFC 3339.
    pub(super) fn oci_annotations(&self, created: Option<&str>) -> BTreeMap<String, String> {
        const PREFIX: &str = "org.opencontainers.image.";
        let authors: Vec<String> = self
            .maintainers
            .iter()
            .map(|maintainer| match maintainer.email.as_str() {
                "" => maintainer.name.clone(),
                email => format!("{} ({email})", maintainer.name),
            })
            .collect();
        let mut annotations = BTreeMap::new();
        for (key, value) in [
            ("description", self.description.as_str()),
            ("title", &self.name),
            ("version", &self.version),
            ("url", &self.home),
            ("created", created.unwrap_or_default()),
            ("source", self.sources.first().map_or("", String::as_str)),
            ("authors", &authors.join(", ")),
        ] {
            if !value.trim().is_empty() {
                annotations.insert(format!("{PREFIX}{key}"), value.to_owned());
            }
        }
        // Those of the chart win, except over its name and version.
        for (key, value) in &self.annotations {
            let fixed = key
                .strip_prefix(PREFIX)
                .is_some_and(|key| matches!(key, "title" | "version"));
            if !fixed {
                annotations.insert(key.clone(), value.clone());
            }
        }
        annotations
    }
}

fn annotations(fields: &Fields) -> Result<BTreeMap<String, String>, Error> {
    let entries = match fields.get("annotations") {
        Yaml::Null | Yaml::BadValue => return Ok(BTreeMap::new()),
        Yaml::Hash(entries) => entries.iter(),
        _ => return Err(invalid("Chart.yaml: `annotations` is not a mapping".into())),
    };
    entries
        .map(|(key, value)| Some((text(key)?, text(value)?)))
        .collect::<Option<_>>()
        .ok_or_else(|| invalid("Chart.yaml: `annotations` has a value that is not a text".into()))
}

/// JSON as Go writes it, which escapes some characters inside strings.
pub(super) fn go_json(value: &impl Serialize) -> Result<String, Error> {
    let mut json = serde_json::to_string(value)?;
    // None of these occurs outside of a string.
    for (character, escaped) in [
        ('<', "\\u003c"),
        ('>', "\\u003e"),
        ('&', "\\u0026"),
        ('\u{2028}', "\\u2028"),
        ('\u{2029}', "\\u2029"),
    ] {
        json = json.replace(character, escaped);
    }
    Ok(json)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn error(chart: &str) -> String {
        Metadata::parse(chart, None).unwrap_err().to_string()
    }

    #[test]
    fn unquoted_values_become_text_as_in_helm() {
        let metadata = Metadata::parse(
            "name: app\nversion: 1.0.0\nappVersion: 1.20\ndescription: true\nicon: ~\n\
             keywords: [1, 2.50, a]\ndeprecated: yes",
            None,
        )
        .unwrap();
        assert_eq!(
            go_json(&metadata).unwrap(),
            r#"{"name":"app","version":"1.0.0","description":"true","keywords":["1","2.5","a"],"apiVersion":"v1","appVersion":"1.2","deprecated":true}"#
        );
    }

    #[test]
    fn requirements_of_old_charts_are_dependencies() {
        let requirements = "dependencies:\n- name: redis\n  version: ~1\n  enabled: true\n";
        let chart = "name: app\nversion: 1.0.0\n";
        let metadata = Metadata::parse(chart, Some(requirements)).unwrap();
        assert_eq!(
            go_json(&metadata.dependencies).unwrap(),
            r#"[{"name":"redis","version":"~1","repository":"","enabled":true}]"#
        );
        for empty in ["", "dependencies:"] {
            let metadata = Metadata::parse(chart, Some(empty)).unwrap();
            assert!(metadata.dependencies.is_empty());
        }
    }

    #[test]
    fn text_is_cleaned() {
        assert_eq!(sanitise("a\n\tb\u{7}\u{200b}\u{a0}żó — 日"), "a  b żó — 日");
    }

    #[test]
    fn invalid_metadata_is_refused_with_the_reason() {
        for (chart, expected) in [
            ("", "not a mapping"),
            ("- a", "not a mapping"),
            ("a: [", "not valid YAML"),
            ("version: 1.0.0", "`name`"),
            ("name: a/b\nversion: 1.0.0", "`name`"),
            ("name: ..\nversion: 1.0.0", "`name`"),
            ("name: app", "no `version`"),
            ("name: [a]\nversion: 1.0.0", "`name` is not a text"),
            ("name: a\nversion: 1.0.0\ntype: x", "`type`"),
            (
                "name: a\nversion: 1.0.0\nkeywords: x",
                "`keywords` is not a list",
            ),
            (
                "name: a\nversion: 1.0.0\nmaintainers: [~]",
                "`maintainers`[0] is not a mapping",
            ),
            (
                "name: a\nversion: 1.0.0\nannotations: {a: [1]}",
                "`annotations`",
            ),
        ] {
            let err = error(chart);
            assert!(err.contains(expected), "{chart}: {err}");
        }
    }
}
