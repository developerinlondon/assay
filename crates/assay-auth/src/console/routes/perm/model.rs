//! The tenant's agents, teams and message edges as the permissions screens
//! see them. Teams are the tenant's groups; an edge is a `message_send`
//! tuple, direct or through a team, resolved in memory so a screen with
//! hundreds of cells costs a handful of queries.

use std::collections::{BTreeSet, HashMap, HashSet};

use axum::http::StatusCode;
use axum::response::Response;

use crate::console::perm_store::{ActionGrant, AgentDetails, PermStore};
use crate::console::routes::subjects::{all_tuples, group_object, object_filter};
use crate::console::routes::{console_store, fail, internal, now_secs, zanzibar};
use crate::ctx::AuthCtx;
use crate::principal::{AGENT_TYPE, GROUP_TYPE, MEMBER_RELATION, MESSAGE_SEND};
use crate::store::AgentInstance;
use crate::store::lifecycle::AgentProfile;
use crate::zanzibar::{ObjectRef, SubjectRef};

const MAX_NESTING: usize = 5;

pub type Fail = Box<Response>;

pub fn perm(ctx: &AuthCtx) -> Result<&dyn PermStore, Fail> {
    ctx.console
        .as_deref()
        .and_then(|c| c.perm())
        .ok_or_else(|| {
            fail(
                StatusCode::SERVICE_UNAVAILABLE,
                "permissions store not configured",
            )
        })
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Via {
    Direct,
    Team(String),
}

#[derive(Clone, Debug)]
pub struct Team {
    pub slug: String,
    pub name: String,
    pub members: BTreeSet<String>,
}

#[derive(Clone, Debug)]
pub struct Agent {
    pub instance: AgentInstance,
    pub details: AgentDetails,
    pub profile: Option<AgentProfile>,
}

impl Agent {
    pub fn name(&self) -> &str {
        self.details
            .display_name
            .as_deref()
            .filter(|n| !n.is_empty())
            .unwrap_or(&self.instance.display_name)
    }

    pub fn active(&self) -> bool {
        self.instance.status == "active"
    }
}

pub struct Directory {
    pub tenant: String,
    pub agents: Vec<Agent>,
    pub teams: Vec<Team>,
    /// `(sender DID, recipient DID)` to how the send is allowed.
    pub edges: HashMap<(String, String), Via>,
    /// The pairs a team entry allows, whether or not a direct tuple also does.
    pub team_edges: HashSet<(String, String)>,
    pub action_grants: Vec<ActionGrant>,
}

fn nested_members(
    direct: &HashMap<String, Vec<SubjectRef>>,
    slug: &str,
    depth: usize,
    seen: &mut BTreeSet<String>,
    out: &mut BTreeSet<String>,
) {
    if depth > MAX_NESTING || !seen.insert(slug.to_string()) {
        return;
    }
    for s in direct.get(slug).into_iter().flatten() {
        if s.subject_type == AGENT_TYPE && s.subject_rel.is_empty() {
            out.insert(s.subject_id.clone());
        } else if s.subject_type == GROUP_TYPE
            && s.subject_rel == MEMBER_RELATION
            && let Some((_, inner)) = s.subject_id.split_once('/')
        {
            nested_members(direct, inner, depth + 1, seen, out);
        }
    }
}

impl Directory {
    pub async fn load(ctx: &AuthCtx, tenant: &str) -> Result<Directory, Fail> {
        let identity = crate::agent_identity::identity_store(ctx)?;
        let console = console_store(ctx)?;
        let z = zanzibar(ctx)?;
        let details: HashMap<String, AgentDetails> = perm(ctx)?
            .list_agent_details(tenant)
            .await
            .map_err(|e| internal("list agent details", e))?
            .into_iter()
            .map(|d| (d.instance_id.clone(), d))
            .collect();
        let profiles: HashMap<String, AgentProfile> = identity
            .list_profiles(tenant)
            .await
            .map_err(|e| internal("list profiles", e))?
            .into_iter()
            .map(|p| (p.instance_id.clone(), p))
            .collect();
        let mut instances = identity
            .list_instances(tenant, None)
            .await
            .map_err(|e| internal("list agents", e))?;
        instances.sort_by(|a, b| {
            (a.created_at, &a.id)
                .partial_cmp(&(b.created_at, &b.id))
                .unwrap_or(std::cmp::Ordering::Equal)
        });
        let agents: Vec<Agent> = instances
            .into_iter()
            .map(|instance| Agent {
                details: details
                    .get(&instance.id)
                    .cloned()
                    .unwrap_or_else(|| AgentDetails {
                        instance_id: instance.id.clone(),
                        tenant_id: tenant.to_string(),
                        ..AgentDetails::default()
                    }),
                profile: profiles.get(&instance.id).cloned(),
                instance,
            })
            .collect();

        let groups = console
            .list_groups(tenant)
            .await
            .map_err(|e| internal("list groups", e))?;
        let mut direct: HashMap<String, Vec<SubjectRef>> = HashMap::new();
        for g in &groups {
            let object = group_object(tenant, &g.slug);
            let tuples =
                all_tuples(z.as_ref(), object_filter(&object, Some(MEMBER_RELATION))).await?;
            direct.insert(g.slug.clone(), tuples.iter().map(|t| t.subject()).collect());
        }
        let mut teams: Vec<Team> = groups
            .iter()
            .map(|g| {
                let mut members = BTreeSet::new();
                nested_members(&direct, &g.slug, 0, &mut BTreeSet::new(), &mut members);
                Team {
                    slug: g.slug.clone(),
                    name: g.name.clone(),
                    members,
                }
            })
            .collect();
        teams.sort_by(|a, b| a.slug.cmp(&b.slug));

        let mut edges = HashMap::new();
        let mut team_edges = HashSet::new();
        for recipient in &agents {
            let object = ObjectRef::new(AGENT_TYPE, recipient.instance.did.clone());
            let tuples = all_tuples(z.as_ref(), object_filter(&object, Some(MESSAGE_SEND))).await?;
            for t in tuples {
                let s = t.subject();
                if s.subject_type == AGENT_TYPE && s.subject_rel.is_empty() {
                    edges.insert((s.subject_id, recipient.instance.did.clone()), Via::Direct);
                } else if s.subject_type == GROUP_TYPE
                    && s.subject_rel == MEMBER_RELATION
                    && let Some((t_id, slug)) = s.subject_id.split_once('/')
                    && t_id == tenant
                    && let Some(team) = teams.iter().find(|x| x.slug == slug)
                {
                    for member in &team.members {
                        team_edges.insert((member.clone(), recipient.instance.did.clone()));
                        edges
                            .entry((member.clone(), recipient.instance.did.clone()))
                            .or_insert_with(|| Via::Team(team.slug.clone()));
                    }
                }
            }
        }
        edges.retain(|(from, to), _| from != to);
        let action_grants = perm(ctx)?
            .list_action_grants(tenant)
            .await
            .map_err(|e| internal("list action grants", e))?;
        Ok(Directory {
            tenant: tenant.to_string(),
            agents,
            teams,
            edges,
            team_edges,
            action_grants,
        })
    }

    pub fn by_ref(&self, id_or_did: &str) -> Option<&Agent> {
        self.agents
            .iter()
            .find(|a| a.instance.id == id_or_did || a.instance.did == id_or_did)
    }

    pub fn team_of(&self, did: &str) -> Option<&Team> {
        self.teams.iter().find(|t| t.members.contains(did))
    }

    pub fn team_by_slug(&self, slug: &str) -> Option<&Team> {
        self.teams.iter().find(|t| t.slug == slug)
    }

    pub fn name_of(&self, did: &str) -> String {
        self.by_ref(did)
            .map(|a| a.name().to_string())
            .unwrap_or_else(|| did.to_string())
    }

    pub fn edge(&self, from: &str, to: &str) -> Option<&Via> {
        self.edges.get(&(from.to_string(), to.to_string()))
    }

    /// Explicit entries on the agent: its own message tuples as sender and
    /// its own action grants, not counting team defaults.
    pub fn explicit_grants(&self, did: &str) -> usize {
        let sends = self
            .edges
            .iter()
            .filter(|((from, _), via)| from == did && **via == Via::Direct)
            .count();
        let actions = self
            .action_grants
            .iter()
            .filter(|g| g.subject == did)
            .count();
        sends + actions
    }

    /// The agent's team default for an action, when its team holds a live
    /// entry.
    pub fn team_default(&self, did: &str, service: &str, action: &str) -> Option<Via> {
        let now = now_secs();
        let team = self.team_of(did)?;
        let subject = format!(
            "{GROUP_TYPE}:{}/{}#{MEMBER_RELATION}",
            self.tenant, team.slug
        );
        self.action_grants
            .iter()
            .find(|g| {
                g.service == service
                    && g.action == action
                    && g.subject == subject
                    && g.expires_at.is_none_or(|e| e > now)
            })
            .map(|_| Via::Team(team.slug.clone()))
    }

    /// The row for `did` on `service`/`action`: own entry first, then the
    /// agent's team. Lapsed entries do not count.
    pub fn action_row(&self, did: &str, service: &str, action: &str) -> ActionState {
        let now = now_secs();
        let own = self
            .action_grants
            .iter()
            .find(|g| g.subject == did && g.service == service && g.action == action);
        match own {
            Some(g) => ActionState {
                effective: g.expires_at.is_none_or(|e| e > now).then_some(Via::Direct),
                own: Some(g.clone()),
            },
            None => ActionState {
                own: None,
                effective: self.team_default(did, service, action),
            },
        }
    }
}

pub struct ActionState {
    pub own: Option<ActionGrant>,
    pub effective: Option<Via>,
}
