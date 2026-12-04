use std::sync::Arc;

use hubdouble_admin::TxCatalogOverride;
use hubdouble_ext::{GitHubCatalog, GitHubRepoRef};
use hubdouble_model::{ApiError, Config};
use hubdouble_store::{Accounts, Repos, Store};

pub(crate) struct StoreGitHubCatalog {
    store: Store,
    config: Arc<Config>,
    tx_override: TxCatalogOverride,
}

impl StoreGitHubCatalog {
    pub(crate) fn new(
        store: Store,
        config: Arc<Config>,
        tx_override: TxCatalogOverride,
    ) -> StoreGitHubCatalog {
        StoreGitHubCatalog {
            store,
            config,
            tx_override,
        }
    }
}

impl GitHubCatalog for StoreGitHubCatalog {
    fn repo_by_full_name(&self, owner: &str, name: &str) -> Option<GitHubRepoRef> {
        if let Some(catalog) = self.tx_override.current() {
            return catalog.repo_by_full_name(owner, name);
        }
        self.store
            .view(|tx| {
                let Some(owner_account) = tx.table::<Accounts>().by_login(owner) else {
                    return Ok::<_, ApiError>(None);
                };
                let Some(repo) = tx.table::<Repos>().by_name(owner_account.id, name) else {
                    return Ok(None);
                };
                let full_name = format!("{}/{}", owner_account.login, repo.name);
                let web_url = format!("{}/{full_name}", tx.config().web_url);
                Ok(Some(GitHubRepoRef {
                    id: repo.id,
                    owner: owner_account.login.clone(),
                    name: repo.name.clone(),
                    full_name,
                    default_branch: repo.default_branch.clone(),
                    private: repo.is_private(),
                    web_url,
                }))
            })
            .ok()
            .flatten()
    }

    fn repo_by_id(&self, id: i64) -> Option<GitHubRepoRef> {
        if let Some(catalog) = self.tx_override.current() {
            return catalog.repo_by_id(id);
        }
        self.store
            .view(|tx| {
                let Some(repo) = tx.table::<Repos>().get(id) else {
                    return Ok::<_, ApiError>(None);
                };
                let owner = tx.table::<Accounts>().author(repo.owner_id);
                let full_name = format!("{}/{}", owner.login, repo.name);
                let web_url = format!("{}/{full_name}", tx.config().web_url);
                Ok(Some(GitHubRepoRef {
                    id: repo.id,
                    owner: owner.login.clone(),
                    name: repo.name.clone(),
                    full_name,
                    default_branch: repo.default_branch.clone(),
                    private: repo.is_private(),
                    web_url,
                }))
            })
            .ok()
            .flatten()
    }

    fn repos(&self) -> Vec<GitHubRepoRef> {
        if let Some(catalog) = self.tx_override.current() {
            return catalog.repos();
        }
        self.store
            .view(|tx| {
                let accounts = tx.table::<Accounts>();
                let web = &tx.config().web_url;
                let items = tx
                    .table::<Repos>()
                    .iter()
                    .map(|repo| {
                        let owner = accounts.author(repo.owner_id);
                        let full_name = format!("{}/{}", owner.login, repo.name);
                        GitHubRepoRef {
                            id: repo.id,
                            owner: owner.login.clone(),
                            name: repo.name.clone(),
                            web_url: format!("{web}/{full_name}"),
                            full_name,
                            default_branch: repo.default_branch.clone(),
                            private: repo.is_private(),
                        }
                    })
                    .collect();
                Ok::<_, ApiError>(items)
            })
            .unwrap_or_default()
    }

    fn github_base_url(&self) -> &str {
        &self.config.base_url
    }

    fn github_web_url(&self) -> &str {
        &self.config.web_url
    }
}
