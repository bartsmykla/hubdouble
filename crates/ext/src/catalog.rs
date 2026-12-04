/// Read-only projection of a seeded GitHub repository exposed to extensions.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GitHubRepoRef {
    pub id: i64,
    pub owner: String,
    pub name: String,
    pub full_name: String,
    pub default_branch: String,
    pub private: bool,
    pub web_url: String,
}

/// Read-only view into the GitHub store for extensions that cross-reference GitHub repositories.
///
/// Lock order: resolve [`GitHubCatalog`] lookups before acquiring an [`crate::ExtStore`] lock,
/// because coordinated seeding and unified reset hold GitHub's store write lock before locking
/// extension stores.
pub trait GitHubCatalog: Send + Sync + 'static {
    fn repo_by_full_name(&self, owner: &str, name: &str) -> Option<GitHubRepoRef>;
    fn repo_by_id(&self, id: i64) -> Option<GitHubRepoRef>;
    fn repos(&self) -> Vec<GitHubRepoRef>;
    fn github_base_url(&self) -> &str;
    fn github_web_url(&self) -> &str;
}

/// An empty [`GitHubCatalog`] for standalone extension unit tests.
#[derive(Debug, Clone)]
pub struct EmptyGitHubCatalog {
    pub base_url: String,
    pub web_url: String,
}

impl Default for EmptyGitHubCatalog {
    fn default() -> EmptyGitHubCatalog {
        EmptyGitHubCatalog {
            base_url: "http://localhost:8000".to_owned(),
            web_url: "https://github.com".to_owned(),
        }
    }
}

impl GitHubCatalog for EmptyGitHubCatalog {
    fn repo_by_full_name(&self, _owner: &str, _name: &str) -> Option<GitHubRepoRef> {
        None
    }

    fn repo_by_id(&self, _id: i64) -> Option<GitHubRepoRef> {
        None
    }

    fn repos(&self) -> Vec<GitHubRepoRef> {
        Vec::new()
    }

    fn github_base_url(&self) -> &str {
        &self.base_url
    }

    fn github_web_url(&self) -> &str {
        &self.web_url
    }
}
