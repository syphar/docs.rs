use serde::Serialize;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, sqlx::Type)]
#[sqlx(type_name = "feature")]
pub struct Feature {
    pub name: String,
    pub subfeatures: Vec<String>,
    pub documentation: Option<String>,
}

impl Feature {
    pub fn new(name: String, subfeatures: Vec<String>, documentation: Option<String>) -> Self {
        Feature {
            name,
            subfeatures,
            documentation,
        }
    }

    pub fn is_private(&self) -> bool {
        self.name.starts_with('_')
    }
}
