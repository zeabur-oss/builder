//! What the controller deletes: only repositories an earlier `Build` of the name pushed to, and
//! only the Job of the run it cancels. Also what it does when the API server refuses a Job. Each
//! scenario runs against an in-memory API server. Those that need no refused request also run
//! against a real one.
#![expect(
    clippy::disallowed_types,
    reason = "the fake API server stores objects of any kind"
)]

use std::collections::BTreeSet;
use std::convert::Infallible;
use std::sync::{Mutex, PoisonError};

use backon::{ConstantBuilder, Retryable as _};
use bytes::Bytes;
use http::{Method, Request, Response};
use http_body_util::{BodyExt as _, Full};
use hyper::service::service_fn;
use hyper_util::rt::TokioIo;
use k8s_openapi::apimachinery::pkg::apis::meta::v1::Time;
use serde_json::{Value, json};
use zeabur_builder_api::annotations;
use zeabur_builder_api::build::{Attempt, LastRun, SourceStatus};
use zeabur_builder_jobspec::Placement;
use zeabur_builder_jobspec::buildkitd::Resources;

use super::*;

const NAME: &str = "api";
/// An Ed25519 key as PKCS#8 v1.
const KEY: &str = "-----BEGIN PRIVATE KEY-----\n\
    MC4CAQAwBQYDK2VwBCIEIAcHBwcHBwcHBwcHBwcHBwcHBwcHBwcHBwcHBwcHBwcH\n\
    -----END PRIVATE KEY-----\n";

fn lock<T>(shared: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    shared.lock().unwrap_or_else(PoisonError::into_inner)
}

/// What happens to the next matching request instead of the normal handling.
#[derive(Clone, Copy)]
enum Fault {
    /// It is answered with a 500.
    Refuse,
    /// It is answered with a 422, as when an admission policy denies it.
    Invalid,
    TooLarge,
    /// Another object of the name takes the place of the stored one just before it.
    Replace,
}

/// An in-memory API server. It keeps `uid`, `resourceVersion`, finalizers and delete preconditions
/// as kube-apiserver does.
#[derive(Default)]
struct Cluster {
    /// By path.
    objects: BTreeMap<String, Value>,
    serial: u64,
    /// The method and the end of the path of the request it applies to, once.
    fault: Option<(Method, String, Fault)>,
}

fn failure(code: u16, reason: &str) -> (u16, Value) {
    let status = json!({
        "apiVersion": "v1", "kind": "Status", "status": "Failure",
        "reason": reason, "message": reason, "code": code,
    });
    (code, status)
}

fn has_finalizers(object: &Value) -> bool {
    object["metadata"]["finalizers"]
        .as_array()
        .is_some_and(|all| !all.is_empty())
}

/// A JSON merge patch (RFC 7386).
fn merge(target: &mut Value, patch: &Value) {
    let Some(patch) = patch.as_object() else {
        *target = patch.clone();
        return;
    };
    for (key, value) in patch {
        merge(&mut target[key], value);
    }
}

impl Cluster {
    fn put(&mut self, path: String, mut object: Value) -> Value {
        self.serial += 1;
        object["metadata"]["resourceVersion"] = json!(self.serial.to_string());
        self.objects.insert(path, object.clone());
        object
    }

    fn create(&mut self, collection: &str, mut object: Value) -> (u16, Value) {
        self.serial += 1;
        if object["metadata"]["name"].is_null() {
            let prefix = object["metadata"]["generateName"]
                .as_str()
                .unwrap_or_default();
            object["metadata"]["name"] = json!(format!("{prefix}{}", self.serial));
        }
        let name = object["metadata"]["name"].as_str().unwrap_or_default();
        let path = format!("{collection}/{name}");
        if self.objects.contains_key(&path) {
            return failure(409, "AlreadyExists");
        }
        object["metadata"]["uid"] = json!(format!("uid-{}", self.serial));
        object["metadata"]["generation"] = json!(1);
        (201, self.put(path, object))
    }

    /// The objects right below `collection`, of the `Build` in a `spec.buildRef` selector.
    fn list(&self, collection: &str, query: &str) -> (u16, Value) {
        let build = query
            .split("spec.buildRef%3D")
            .nth(1)
            .map(|rest| rest.split('&').next().unwrap_or_default());
        let items: Vec<&Value> = self
            .objects
            .iter()
            .filter(|(path, _)| {
                path.rsplit_once('/')
                    .is_some_and(|(up, _)| up == collection)
            })
            .map(|(_, object)| object)
            .filter(|o| build.is_none_or(|b| o["spec"]["buildRef"] == b))
            .collect();
        let list = json!({"apiVersion": "v1", "kind": "List", "metadata": {}, "items": items});
        (200, list)
    }

    fn answer(&mut self, method: &Method, path: &str, query: &str, body: &[u8]) -> (u16, Value) {
        let fault = self
            .fault
            .take_if(|(m, end, _)| m == method && path.ends_with(end.as_str()));
        match fault {
            Some((.., Fault::Refuse)) => return failure(500, "InternalError"),
            Some((.., Fault::TooLarge)) => return failure(413, "RequestEntityTooLarge"),
            Some((.., Fault::Invalid)) => return failure(422, "Invalid"),
            Some((.., Fault::Replace)) => {
                if let Some(object) = self.objects.get_mut(path) {
                    object["metadata"]["uid"] = json!("another");
                    object["metadata"]["ownerReferences"] = json!([]);
                }
            }
            None => {}
        }
        let sent: Value = serde_json::from_slice(body).unwrap_or_default();
        if *method == Method::POST {
            return self.create(path, sent);
        }
        let status = path.strip_suffix("/status");
        let path = status.unwrap_or(path);
        let Some(mut stored) = self.objects.get(path).cloned() else {
            let collections = ["builds", "buildruns", "events", "jobs", "pods"];
            let last = path.rsplit('/').next().unwrap_or_default();
            // A server-side apply creates the object.
            if *method == Method::PATCH && status.is_none() && !sent["kind"].is_null() {
                if !sent["metadata"]["uid"].is_null() {
                    return failure(409, "Conflict");
                }
                let collection = path.rsplit_once('/').map_or("", |(up, _)| up);
                return self.create(collection, sent);
            }
            return if *method == Method::GET && collections.contains(&last) {
                self.list(path, query)
            } else {
                failure(404, "NotFound")
            };
        };
        let meta = &stored["metadata"];
        match method.as_str() {
            "GET" => (200, stored),
            "PATCH" if status.is_some() => {
                #[derive(serde::Deserialize)]
                struct RequestMeta {
                    metadata: ObjectMeta,
                }
                let requested: RequestMeta = serde_json::from_slice(body).unwrap();
                let current: ObjectMeta = serde_json::from_value(meta.clone()).unwrap();
                if requested.metadata.resource_version.is_some()
                    && requested.metadata.resource_version != current.resource_version
                {
                    return failure(409, "Conflict");
                }
                stored["status"] = sent["status"].clone();
                (200, self.put(path.to_owned(), stored))
            }
            "PATCH" => {
                if ["uid", "resourceVersion"].iter().any(|key| {
                    !sent["metadata"][key].is_null() && sent["metadata"][key] != meta[key]
                }) {
                    return failure(409, "Conflict");
                }
                // A server-side apply names the object's kind; a merge patch here does not.
                if sent["kind"].is_null() {
                    merge(&mut stored, &sent);
                } else {
                    let own = &sent["metadata"]["finalizers"][0];
                    let mut all = meta["finalizers"].as_array().cloned().unwrap_or_default();
                    if !own.is_null() && !all.contains(own) {
                        if !meta["deletionTimestamp"].is_null() {
                            return failure(422, "Invalid");
                        }
                        all.push(own.clone());
                    }
                    stored["metadata"]["finalizers"] = json!(all);
                }
                if !stored["metadata"]["deletionTimestamp"].is_null() && !has_finalizers(&stored) {
                    self.objects.remove(path);
                    return (200, stored);
                }
                (200, self.put(path.to_owned(), stored))
            }
            "DELETE" => {
                let want = &sent["preconditions"];
                if ["uid", "resourceVersion"]
                    .iter()
                    .any(|key| !want[key].is_null() && want[key] != meta[key])
                {
                    return failure(409, "Conflict");
                }
                if has_finalizers(&stored) {
                    stored["metadata"]["deletionTimestamp"] = json!("2026-10-22T07:00:00Z");
                    return (200, self.put(path.to_owned(), stored));
                }
                self.objects.remove(path);
                (200, stored)
            }
            _ => failure(405, "MethodNotAllowed"),
        }
    }
}

fn client(cluster: &Arc<Mutex<Cluster>>) -> Client {
    let cluster = Arc::clone(cluster);
    let service = tower::service_fn(move |request: Request<kube::client::Body>| {
        let cluster = Arc::clone(&cluster);
        async move {
            let (parts, body) = request.into_parts();
            let body = body.collect().await.unwrap().to_bytes();
            let query = parts.uri.query().unwrap_or_default();
            let (code, answer) =
                lock(&cluster).answer(&parts.method, parts.uri.path(), query, &body);
            let response = Response::builder()
                .status(code)
                .header("content-type", "application/json")
                .body(Full::new(Bytes::from(answer.to_string())))
                .unwrap();
            Ok::<_, Infallible>(response)
        }
    });
    Client::new(service, "default")
}

/// The tags of an image registry, as `<repository>:<tag>`.
type Images = Arc<Mutex<BTreeSet<String>>>;

/// Lists, reads and deletes one manifest per tag.
fn registry_answer(images: &Images, method: &Method, path: &str) -> Response<Full<Bytes>> {
    let path = path.trim_start_matches("/v2/");
    let digest = |image: &str| zeabur_builder_core::archive::sha256(image.as_bytes());
    let mut response = Response::builder();
    let mut body = json!({});
    if let Some(repository) = path.strip_suffix("/tags/list") {
        let tags: Vec<_> = lock(images)
            .iter()
            .filter_map(|image| image.strip_prefix(repository)?.strip_prefix(':'))
            .map(str::to_owned)
            .collect();
        body = json!({"name": repository, "tags": tags});
    } else if let Some((repository, reference)) = path.split_once("/manifests/") {
        if *method == Method::DELETE {
            lock(images).retain(|image| digest(image) != reference);
            response = response.status(202);
        } else {
            let image = format!("{repository}:{reference}");
            response = if lock(images).contains(&image) {
                response.header("docker-content-digest", digest(&image))
            } else {
                response.status(404)
            };
        }
    }
    response
        .body(Full::new(Bytes::from(body.to_string())))
        .unwrap()
}

/// Serves an image registry on a port of its own; returns its host and its tags.
async fn serve_registry() -> (String, Images) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let host = listener.local_addr().unwrap().to_string();
    let images = Images::default();
    let served = Arc::clone(&images);
    tokio::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            let images = Arc::clone(&served);
            let service = service_fn(move |request: Request<hyper::body::Incoming>| {
                let answer = registry_answer(&images, request.method(), request.uri().path());
                async move { Ok::<_, Infallible>(answer) }
            });
            tokio::spawn(
                hyper::server::conn::http1::Builder::new()
                    .serve_connection(TokioIo::new(stream), service),
            );
        }
    });
    (host, images)
}

fn settings(namespace: &str, default_registry: &str) -> Settings {
    let resources = Resources::default();
    Settings {
        namespace: namespace.to_owned(),
        daemon: Arc::new(daemon::Settings {
            namespace: namespace.to_owned(),
            image: "moby/buildkit".to_owned(),
            config_map: "buildkitd".to_owned(),
            cache_size: "20Gi".to_owned(),
            storage_class: None,
            runtime_class: None,
            resources,
            idle_after: Duration::from_mins(10),
            placement: Placement::default(),
        }),
        max_concurrent: 1,
        max_cluster_builds: 1,
        ceiling: decide::Ceiling {
            cpu: None,
            memory: None,
        },
        default_registry: default_registry.to_owned(),
        registry_ca: None,
        registry_http: true,
        forge: false,
        allowed_private_hosts: Vec::new(),
        registry_token_key: (namespace.to_owned(), "registry-key".to_owned()),
        job_image: "builder-job".to_owned(),
        job_memory: JobMemory {
            request: "128Mi".to_owned(),
            limit: "512Mi".to_owned(),
        },
        job_deadline_seconds: 3600,
        job_ttl: Duration::from_mins(10),
        github_app_secret: "github-app".to_owned(),
        github_app_grants: "github-app-installations".to_owned(),
        namespace_role: None,
        webhook: None,
    }
}

fn context(client: &Client, namespace: &str, default_registry: &str) -> Arc<Context> {
    let connector = Connector::new(Vec::new());
    let http = remote::build_client(connector.clone()).unwrap();
    let settings = settings(namespace, default_registry);
    let github = GitHub::new(
        client,
        remote::http_client().unwrap(),
        namespace,
        settings.github_app_secret.clone(),
        settings.github_app_grants.clone(),
    );
    Arc::new(Context {
        client: client.clone(),
        resolver: Resolver::new(connector, http.clone()),
        http,
        registry_ca: None,
        recorder: Recorder::new(client.clone(), MANAGER.into()),
        settings,
        github: Arc::new(github),
        admitting: Arc::default(),
        runs: kube::runtime::reflector::store().0,
    })
}

/// A controller, its API server and its registry.
struct World {
    ctx: Arc<Context>,
    namespace: String,
    builder: String,
    images: Images,
    /// The API server, when it is the fake one.
    fake: Option<Arc<Mutex<Cluster>>>,
}

impl World {
    async fn new(client: Client, fake: Option<Arc<Mutex<Cluster>>>, namespace: &str) -> Self {
        let (host, images) = serve_registry().await;
        let world = Self {
            ctx: context(&client, namespace, &host),
            namespace: namespace.to_owned(),
            builder: namespace.to_owned(),
            images,
            fake,
        };
        let builder: ClusterBuilder = serde_json::from_value(json!({
            "apiVersion": "builder.zeabur.com/v1alpha1", "kind": "ClusterBuilder",
            "metadata": {"name": world.builder},
            "spec": {"type": "dockerfile", "frontend": {"type": "dockerfile.v0"}},
        }))
        .unwrap();
        write::create_once(&Api::all(client.clone()), &builder)
            .await
            .unwrap();
        let key = Secret {
            metadata: ObjectMeta {
                name: Some("registry-key".to_owned()),
                ..ObjectMeta::default()
            },
            data: Some(BTreeMap::from([(
                "tls.key".to_owned(),
                ByteString(KEY.as_bytes().to_vec()),
            )])),
            ..Secret::default()
        };
        write::create_once(&world.api::<Secret>(), &key)
            .await
            .unwrap();
        world
    }

    async fn in_memory() -> Self {
        let cluster = Arc::<Mutex<Cluster>>::default();
        Self::new(client(&cluster), Some(cluster), "team-a").await
    }

    fn api<K>(&self) -> Api<K>
    where
        K: kube::Resource<DynamicType = (), Scope = k8s_openapi::NamespaceResourceScope>,
    {
        Api::namespaced(self.ctx.client.clone(), &self.namespace)
    }

    /// The next `method` request to a path that ends with `path` meets `fault`, on the fake server.
    fn fault(&self, method: Method, path: &str, fault: Fault) {
        lock(self.fake.as_ref().unwrap()).fault = Some((method, path.to_owned(), fault));
    }

    async fn create_build(&self) -> Build {
        let build: Build = serde_json::from_value(json!({
            "apiVersion": "builder.zeabur.com/v1alpha1", "kind": "Build",
            "metadata": {"name": NAME, "namespace": self.namespace},
            "spec": {
                "source": {"type": "archive"},
                "builderRef": self.builder,
            },
        }))
        .unwrap();
        let Created::New(build) = write::create_once(&self.api(), &build).await.unwrap() else {
            panic!("the Build exists");
        };
        // An earlier run got this archive.
        let status = BuildStatus {
            source: SourceStatus {
                last_attempt: Some(Attempt {
                    revision: digest('a'),
                    time: None,
                }),
                ..SourceStatus::default()
            },
            ..BuildStatus::default()
        };
        apply_status(&self.api(), &build, &status).await.unwrap()
    }

    /// A `Build` that pushed before.
    async fn held_build(&self) -> Build {
        let build = self.create_build().await;
        hold(&self.ctx, &build, None).await.unwrap().unwrap()
    }

    async fn delete_build(&self) {
        self.api::<Build>()
            .delete(NAME, &DeleteParams::default())
            .await
            .unwrap();
    }

    async fn build(&self) -> Option<Build> {
        self.api::<Build>().get_opt(NAME).await.unwrap()
    }

    /// Reconciles the `Build` until it is gone, as the controller does.
    async fn build_goes(&self) {
        (async || match self.build().await {
            Some(build) => {
                reconcile_build(Arc::new(build), Arc::clone(&self.ctx))
                    .await
                    .unwrap();
                Err("the Build stays")
            }
            None => Ok(()),
        })
        .retry(
            ConstantBuilder::default()
                .with_delay(Duration::from_millis(200))
                .with_max_times(150),
        )
        .await
        .unwrap();
    }

    fn repository(&self) -> String {
        format!("{}/{NAME}", self.namespace)
    }

    /// Someone pushes `tag` to the `Build`'s repository.
    fn put_image(&self, tag: &str) {
        lock(&self.images).insert(format!("{}:{tag}", self.repository()));
    }

    /// A run of `build` gets its token and pushes `tag` with it.
    async fn run_pushes(&self, build: &Build, tag: &str) {
        let owned = decide::owned(build, &self.ctx.settings.default_registry).unwrap();
        registry_auth(&self.ctx, build, &owned)
            .await
            .unwrap()
            .unwrap();
        self.put_image(tag);
    }

    fn tags(&self) -> Vec<String> {
        let prefix = format!("{}:", self.repository());
        lock(&self.images)
            .iter()
            .filter_map(|image| image.strip_prefix(&prefix).map(str::to_owned))
            .collect()
    }

    async fn runs(&self) -> Vec<BuildRun> {
        self.api::<BuildRun>()
            .list(&ListParams::default())
            .await
            .unwrap()
            .items
    }

    async fn phase(&self, run: &BuildRun) -> Option<Phase> {
        let run = self.api::<BuildRun>().get(&run.name_any()).await.unwrap();
        run.status.and_then(|s| s.phase)
    }

    /// A Job under the name of `run`, controlled by `run` when it is its `own`.
    async fn create_job(&self, run: &BuildRun, own: bool) {
        let job: Job = serde_json::from_value(json!({
            "apiVersion": "batch/v1", "kind": "Job",
            "metadata": {
                "name": run.name_any(),
                "ownerReferences": own.then(|| run.controller_owner_ref(&())).into_iter()
                    .flatten().collect::<Vec<_>>(),
            },
            "spec": {"template": {"spec": {
                "restartPolicy": "Never",
                "containers": [{"name": "build", "image": "builder-job", "imagePullPolicy": "Never"}],
            }}},
        }))
        .unwrap();
        write::create_once(&self.api(), &job).await.unwrap();
    }

    async fn has_job(&self, run: &BuildRun) -> bool {
        self.api::<Job>()
            .get_opt(&run.name_any())
            .await
            .unwrap()
            .is_some()
    }

    /// A `Build` with its first run, which has not ended.
    async fn build_with_run(&self) -> (Build, BuildRun) {
        let build = self.create_build().await;
        reconcile_build(Arc::new(build), Arc::clone(&self.ctx))
            .await
            .unwrap();
        let [run] = <[BuildRun; 1]>::try_from(self.runs().await).unwrap();
        (self.api::<Build>().get(NAME).await.unwrap(), run)
    }

    /// A run in a Namespace that exists, as a daemon needs.
    async fn startable_run(&self) -> BuildRun {
        let (_, run) = self.build_with_run().await;
        let namespace: Namespace =
            serde_json::from_value(json!({"metadata": {"name": self.namespace}})).unwrap();
        write::create_once(&Api::all(self.ctx.client.clone()), &namespace)
            .await
            .unwrap();
        run
    }

    /// Reconciles `run`, which has no Job, and returns it as stored then.
    async fn start(&self, run: &BuildRun) -> BuildRun {
        let runs = self.api::<BuildRun>();
        let mut run = runs.get(&run.name_any()).await.unwrap();
        let status = run.status.clone().unwrap_or_default();
        Box::pin(start(&self.ctx, &mut run, status)).await.unwrap();
        runs.get(&run.name_any()).await.unwrap()
    }

    /// Another namespace's run, which waits for a slot.
    async fn queue_elsewhere(&self) -> BuildRun {
        let run: BuildRun = serde_json::from_value(json!({
            "metadata": {"name": "other", "namespace": "team-b"}, "spec": {"buildRef": NAME},
        }))
        .unwrap();
        write::create_once(&Api::all(self.ctx.client.clone()), &run)
            .await
            .unwrap();
        run
    }
}

fn digest(of: char) -> String {
    format!("sha256:{}", of.to_string().repeat(64))
}

async fn a_deleted_build_goes_after_its_images(world: &World) {
    let (build, run) = world.build_with_run().await;
    world.run_pushes(&build, "old").await;
    world.create_job(&run, true).await;
    world.delete_build().await;

    let build = world.build().await.expect("the Build waits for its images");
    let action = reconcile_build(Arc::new(build.clone()), Arc::clone(&world.ctx))
        .await
        .unwrap();
    assert_eq!(action, Action::requeue(STOP_POLL));
    assert!(world.runs().await.is_empty(), "the run stays");
    assert_eq!(world.tags(), ["old"], "its Job can still push");

    if world.fake.is_some() {
        // Kubernetes deletes the Job of a deleted run, some time later.
        let action = reconcile_build(Arc::new(build.clone()), Arc::clone(&world.ctx))
            .await
            .unwrap();
        assert_eq!(action, Action::requeue(STOP_POLL));
        assert_eq!(world.tags(), ["old"], "its Job can still push");
        delete_job(
            &world.api(),
            &world.api::<Job>().get(&run.name_any()).await.unwrap(),
        )
        .await
        .unwrap();
    }
    world.build_goes().await;
    assert!(world.tags().is_empty(), "the image stays");

    // A reconcile of the deleted Build from a cache that is behind.
    let new = world.create_build().await;
    world.run_pushes(&new, "new").await;
    world.delete_build().await;
    reconcile_build(Arc::new(build), Arc::clone(&world.ctx))
        .await
        .unwrap();
    assert_eq!(world.tags(), ["new"]);
    world.build_goes().await;
}

/// `failing`: the status write after the run is made fails. Otherwise the second reconcile only
/// starts from the `Build` as it was before that write.
async fn a_reconcile_that_runs_again_makes_no_second_run(world: &World, failing: bool) {
    let build = Arc::new(world.create_build().await);
    if failing {
        world.fault(
            Method::PATCH,
            &format!("builds/{NAME}/status"),
            Fault::Refuse,
        );
    }
    let first = reconcile_build(Arc::clone(&build), Arc::clone(&world.ctx)).await;
    assert_eq!(first.is_err(), failing, "{first:?}");
    assert_eq!(world.runs().await.len(), 1);

    let replay = || reconcile_build(Arc::clone(&build), Arc::clone(&world.ctx));
    if failing {
        let build = world.build().await.unwrap();
        reconcile_build(Arc::new(build), Arc::clone(&world.ctx))
            .await
            .unwrap();
    } else {
        // In the second the run was created in, a reconcile only asks to be called again.
        let refused = (async || match replay().await {
            Ok(action) => Err(action),
            Err(error) => Ok(error),
        })
        .retry(
            ConstantBuilder::default()
                .with_delay(Duration::from_millis(500))
                .with_max_times(6),
        )
        .await
        .unwrap();
        assert!(matches!(refused, ControllerError::Kube(kube::Error::Api(e)) if e.is_conflict()));
    }
    assert_eq!(world.runs().await.len(), 1);
}

async fn images_by_hand_stay_when_the_build_never_pushed(world: &World) {
    world.put_image("by-hand");
    world.create_build().await;
    // The controller resolves the source of a suspended `Build` and starts no run.
    let suspended = json!({"spec": {"suspend": true}});
    let build = world
        .api::<Build>()
        .patch(NAME, &PatchParams::default(), &Patch::Merge(suspended))
        .await
        .unwrap();
    reconcile_build(Arc::new(build), Arc::clone(&world.ctx))
        .await
        .unwrap();
    assert!(world.runs().await.is_empty());
    world.delete_build().await;
    assert!(world.build().await.is_none(), "the Build waits for nothing");
    assert_eq!(world.tags(), ["by-hand"]);
}

/// Another manager holds the finalizers of a `Build` restored from a backup.
async fn a_restored_build_goes_and_keeps_the_finalizers_of_others(world: &World) {
    let other = "example.com/other";
    let build = world.create_build().await;
    let restored = json!({"metadata": {"finalizers": [other, FINALIZER]}});
    world
        .api::<Build>()
        .patch(NAME, &PatchParams::apply("backup"), &Patch::Merge(restored))
        .await
        .unwrap();
    hold(&world.ctx, &build, None).await.unwrap();
    world.put_image("old");
    world.delete_build().await;

    let build = world.build().await.unwrap();
    reconcile_build(Arc::new(build), Arc::clone(&world.ctx))
        .await
        .unwrap();
    assert_eq!(world.tags(), Vec::<String>::new());
    let build = world.build().await.unwrap();
    assert_eq!(build.finalizers(), [other]);
    write::remove_finalizer(&world.api(), &build, other)
        .await
        .unwrap();
    assert!(world.build().await.is_none());
}

async fn a_cancelled_run_takes_its_own_job_along(world: &World) {
    let (build, run) = world.build_with_run().await;
    world.create_job(&run, true).await;

    // Kubernetes can write the Job between the read and the delete. The controller then reconciles
    // the run again.
    let mut attempts = 0;
    while let Err(error) = cancel_run(&world.ctx, &build, &run.name_any()).await {
        attempts += 1;
        assert!(
            attempts < 5
                && matches!(&error, ControllerError::Kube(kube::Error::Api(e)) if e.is_conflict()),
            "{error}"
        );
    }

    assert!(!world.has_job(&run).await);
    assert_eq!(world.phase(&run).await, Some(Phase::Cancelled));
}

async fn a_cancelled_run_leaves_a_job_it_does_not_control(world: &World) {
    let (build, run) = world.build_with_run().await;
    world.create_job(&run, false).await;

    cancel_run(&world.ctx, &build, &run.name_any())
        .await
        .unwrap();

    assert!(world.has_job(&run).await);
    assert_eq!(world.phase(&run).await, Some(Phase::Cancelled));
}

#[tokio::test]
async fn a_deleted_build_goes_after_its_images_in_memory() {
    Box::pin(a_deleted_build_goes_after_its_images(
        &World::in_memory().await,
    ))
    .await;
}

#[tokio::test]
async fn a_failed_status_write_makes_no_second_run() {
    a_reconcile_that_runs_again_makes_no_second_run(&World::in_memory().await, true).await;
}

#[tokio::test]
async fn images_by_hand_stay_when_the_build_never_pushed_in_memory() {
    images_by_hand_stay_when_the_build_never_pushed(&World::in_memory().await).await;
}

#[tokio::test]
async fn a_restored_build_goes_and_keeps_the_finalizers_of_others_in_memory() {
    a_restored_build_goes_and_keeps_the_finalizers_of_others(&World::in_memory().await).await;
}

#[tokio::test]
async fn a_build_that_pushed_before_the_upgrade_gets_the_finalizer() {
    let world = World::in_memory().await;
    let mut build = world.create_build().await;
    build.spec.suspend = true;
    build.status = Some(BuildStatus {
        last_run: Some(LastRun {
            name: "before".to_owned(),
            revision: Some(digest('a')),
            time: None,
            spec_hash: None,
        }),
        ..BuildStatus::default()
    });
    reconcile_build(Arc::new(build), Arc::clone(&world.ctx))
        .await
        .unwrap();
    assert!(decide::is_held(&world.build().await.unwrap()));
}

#[tokio::test]
async fn a_build_says_why_its_images_are_not_deleted() {
    let world = World::in_memory().await;
    let build = world.create_build().await;
    world.run_pushes(&build, "old").await;
    world.delete_build().await;
    let key = world.api::<Secret>().get("registry-key").await.unwrap();
    world
        .api::<Secret>()
        .delete("registry-key", &DeleteParams::default())
        .await
        .unwrap();

    let build = world.build().await.unwrap();
    assert!(
        reconcile_build(Arc::new(build), Arc::clone(&world.ctx))
            .await
            .is_err()
    );
    let build = world.build().await.expect("the Build waits");
    let ready = build
        .status
        .as_ref()
        .and_then(|s| s.conditions.iter().find(|c| c.kind == ConditionType::Ready))
        .unwrap();
    assert_eq!(ready.reason, ConditionReason::ImagesNotDeleted.to_string());
    assert!(ready.message.contains("registry-key"), "{}", ready.message);

    write::create_once(&world.api::<Secret>(), &key)
        .await
        .unwrap();
    world.build_goes().await;
    assert_eq!(world.tags(), Vec::<String>::new());
}

#[tokio::test]
async fn a_run_made_while_the_ref_was_asked_is_not_replaced() {
    let world = World::in_memory().await;
    let build = world.create_build().await;
    let by_hand: BuildRun = serde_json::from_value(json!({
        "apiVersion": "builder.zeabur.com/v1alpha1", "kind": "BuildRun",
        "metadata": {"name": "by-hand"},
        "spec": {"buildRef": NAME},
    }))
    .unwrap();
    let mut before = Vec::new();
    write::create_once(&world.api(), &by_hand).await.unwrap();

    let next = next_run(
        &world.api(),
        &build,
        &digest('b'),
        &mut before,
        Trigger::Poll,
    )
    .await
    .unwrap();
    assert_eq!(next, Some(decide::NextRun::default()));
    assert_eq!(before.len(), 1);
}

#[tokio::test]
async fn a_run_of_a_deleted_build_starts_no_job() {
    let world = World::in_memory().await;
    let (build, mut run) = world.build_with_run().await;
    world.run_pushes(&build, "old").await;
    world.delete_build().await;
    Box::pin(start(&world.ctx, &mut run, BuildRunStatus::default()))
        .await
        .unwrap();
    assert!(!world.has_job(&run).await);
}

#[tokio::test]
async fn a_cancelled_run_takes_its_own_job_along_in_memory() {
    a_cancelled_run_takes_its_own_job_along(&World::in_memory().await).await;
}

#[tokio::test]
async fn a_cancelled_run_leaves_a_job_it_does_not_control_in_memory() {
    a_cancelled_run_leaves_a_job_it_does_not_control(&World::in_memory().await).await;
}

#[tokio::test]
async fn a_job_that_took_the_name_before_the_deletion_stays() {
    let world = World::in_memory().await;
    let (build, run) = world.build_with_run().await;
    world.create_job(&run, true).await;
    let path = format!("jobs/{}", run.name_any());
    world.fault(Method::DELETE, &path, Fault::Replace);

    let first = cancel_run(&world.ctx, &build, &run.name_any()).await;
    assert!(first.is_err(), "the precondition holds for another Job");
    assert!(world.has_job(&run).await);

    cancel_run(&world.ctx, &build, &run.name_any())
        .await
        .unwrap();
    assert!(world.has_job(&run).await);
    assert_eq!(world.phase(&run).await, Some(Phase::Cancelled));
}

#[tokio::test]
async fn a_run_whose_job_was_not_deleted_is_cancelled_by_the_next_reconcile() {
    let world = World::in_memory().await;
    let (mut build, run) = world.build_with_run().await;
    world.create_job(&run, true).await;
    let started = BuildRunStatus {
        job_ref: Some(run.name_any()),
        spec_hash: Some(decide::spec_hash(&build)),
        ..BuildRunStatus::default()
    };
    apply_run_status(&world.api(), &run, started).await.unwrap();
    build.spec.output.get_or_insert_default().extra_tags = vec!["latest".to_owned()];
    let build = Arc::new(build);
    let path = format!("jobs/{}", run.name_any());
    world.fault(Method::DELETE, &path, Fault::Refuse);

    let first = reconcile_build(Arc::clone(&build), Arc::clone(&world.ctx)).await;
    assert!(first.is_err());
    assert!(world.has_job(&run).await);
    assert_eq!(world.phase(&run).await, None);

    reconcile_build(build, Arc::clone(&world.ctx))
        .await
        .unwrap();
    assert!(!world.has_job(&run).await);
    assert_eq!(world.phase(&run).await, Some(Phase::Cancelled));
    assert_eq!(world.runs().await.len(), 2);
}

#[tokio::test]
async fn a_run_records_what_it_builds_with_and_then_how_its_job_went() {
    let world = World::in_memory().await;
    let (_, mut run) = world.build_with_run().await;
    let job: Job = serde_json::from_value(json!({
        "apiVersion": "batch/v1", "kind": "Job", "metadata": {"name": run.name_any()},
    }))
    .unwrap();
    let inputs = BuildRunStatus {
        builder: Some("railpack".to_owned()),
        ..BuildRunStatus::default()
    };
    let launch = async |run: &mut BuildRun| {
        let made = Ok::<_, String>(job.clone());
        launch(&world.ctx, run, inputs.clone(), made, "pod", Vec::new())
            .await
            .unwrap()
    };

    world.fault(Method::POST, "/jobs", Fault::Invalid);
    let mut refused = run.clone();
    assert_eq!(launch(&mut refused).await, Err("Invalid".to_owned()));
    let failed = run_failed(Reason::InfraError, "Invalid".to_owned());
    finish(&world.ctx, &refused, failed).await.unwrap();
    assert_eq!(world.phase(&run).await, Some(Phase::Failed));

    run = world.api().get(&run.name_any()).await.unwrap();
    launch(&mut run).await.unwrap();
    let saved: BuildRun = world.api().get(&run.name_any()).await.unwrap();
    let status = saved.status.unwrap();
    assert_eq!(status.builder.as_deref(), Some("railpack"));
    assert_eq!(status.job_ref, Some(run.name_any()));
}

#[tokio::test]
async fn a_job_the_api_refuses_permanently_ends_with_a_message() {
    let world = World::in_memory().await;
    let job: Job = serde_json::from_value(json!({
        "apiVersion": "batch/v1", "kind": "Job", "metadata": {"name": NAME},
    }))
    .unwrap();
    world.fault(Method::POST, "/jobs", Fault::Invalid);
    let made = Ok::<_, String>(job);
    let denied = create_job(&world.ctx, &world.namespace, made.clone())
        .await
        .unwrap();
    assert_eq!(denied, Err("Invalid".to_owned()));

    world.fault(Method::POST, "/jobs", Fault::TooLarge);
    let oversized = create_job(&world.ctx, &world.namespace, made.clone()).await;
    assert!(
        matches!(oversized, Ok(Err(message)) if message.contains("spec.env") && message.contains("Secret"))
    );

    world.fault(Method::POST, "/jobs", Fault::Refuse);
    assert!(
        create_job(&world.ctx, &world.namespace, made)
            .await
            .is_err(),
        "a failure of the API server is retried"
    );
}

/// Runs `scenario` in a namespace of its own, which it deletes afterwards.
async fn on_a_cluster(name: &str, scenario: impl AsyncFnOnce(&World)) {
    let client = Client::try_default().await.unwrap();
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let namespaces: Api<Namespace> = Api::all(client.clone());
    let namespace = Namespace {
        metadata: ObjectMeta {
            name: Some(format!("{name}-{nanos}")),
            ..ObjectMeta::default()
        },
        ..Namespace::default()
    };
    write::create_once(&namespaces, &namespace).await.unwrap();
    let world = World::new(client.clone(), None, &namespace.name_any()).await;
    scenario(&world).await;
    Api::<ClusterBuilder>::all(client)
        .delete(&world.builder, &DeleteParams::default())
        .await
        .unwrap();
    namespaces
        .delete(&world.namespace, &DeleteParams::default())
        .await
        .unwrap();
}

#[tokio::test]
#[ignore = "needs a disposable cluster in KUBECONFIG (scripts/ci/kubernetes.sh)"]
async fn deletes_only_its_own_on_a_cluster() {
    use k8s_openapi::apiextensions_apiserver::pkg::apis::apiextensions::v1::CustomResourceDefinition;
    use kube::runtime::wait::{await_condition, conditions};

    let definitions: Api<CustomResourceDefinition> = Api::all(Client::try_default().await.unwrap());
    for definition in zeabur_builder_api::definitions() {
        write::apply(&definitions, &definition).await.unwrap();
        let name = definition.name_any();
        let established =
            await_condition(definitions.clone(), &name, conditions::is_crd_established());
        tokio::time::timeout(Duration::from_secs(30), established)
            .await
            .unwrap()
            .unwrap();
    }
    Box::pin(on_a_cluster(
        "deleted",
        a_deleted_build_goes_after_its_images,
    ))
    .await;
    on_a_cluster("runs-again", async |world: &World| {
        a_reconcile_that_runs_again_makes_no_second_run(world, false).await;
    })
    .await;
    on_a_cluster("by-hand", images_by_hand_stay_when_the_build_never_pushed).await;
    on_a_cluster(
        "restored",
        a_restored_build_goes_and_keeps_the_finalizers_of_others,
    )
    .await;
    on_a_cluster("own-job", a_cancelled_run_takes_its_own_job_along).await;
    on_a_cluster(
        "other-job",
        a_cancelled_run_leaves_a_job_it_does_not_control,
    )
    .await;
}

#[tokio::test]
async fn permission_diagnostics_use_the_configured_role_and_build_namespace() {
    use k8s_openapi::api::authorization::v1::{SelfSubjectAccessReview, SubjectAccessReviewStatus};
    let ns = format!("{}a", "n".repeat(62));
    let expected = ns.clone();
    let reviews = tower::service_fn(move |request: Request<kube::client::Body>| {
        let expected = expected.clone();
        async move {
            let body = request.into_body().collect().await.unwrap().to_bytes();
            let mut review: SelfSubjectAccessReview = serde_json::from_slice(&body).unwrap();
            let attrs = review.spec.resource_attributes.as_ref().unwrap();
            assert_eq!(attrs.namespace.as_ref(), Some(&expected));
            review.status = Some(SubjectAccessReviewStatus {
                allowed: attrs.resource.as_deref() != Some("jobs")
                    || attrs.verb.as_deref() != Some("create"),
                ..SubjectAccessReviewStatus::default()
            });
            Ok::<_, Infallible>(Response::new(Full::new(Bytes::from(
                serde_json::to_vec(&review).unwrap(),
            ))))
        }
    });
    let mut ctx = context(
        &Client::new(reviews, "default"),
        "builder-system",
        "registry",
    );
    Arc::get_mut(&mut ctx).unwrap().settings.namespace_role = Some("project-builder".to_owned());
    let refusal = kube::core::Status::failure("denied", "Forbidden").with_code(403);
    let message = not_allowed(&ctx, &ns, &refusal).await.unwrap().unwrap();
    assert!(message.contains(&format!("create jobs in {ns} (denied)")));
    assert!(message.contains("bind the ClusterRole project-builder"));
}

#[tokio::test]
async fn a_run_without_room_gives_its_slot_back_and_queues_once_its_daemon_is_scheduled() {
    let world = World::in_memory().await;
    let run = world.startable_run().await;
    let pod = zeabur_builder_core::daemon::pod(&world.namespace);
    let unschedulable: Pod = serde_json::from_value(json!({
        "metadata": {"name": pod, "namespace": world.ctx.settings.daemon.namespace},
        "status": {"conditions": [{
            "type": "PodScheduled", "status": "False", "reason": "Unschedulable",
            "message": "1 Insufficient memory.",
        }]},
    }))
    .unwrap();
    let pods = Api::<Pod>::namespaced(
        world.ctx.client.clone(),
        &world.ctx.settings.daemon.namespace,
    );
    write::create_once(&pods, &unschedulable).await.unwrap();
    let next = || world.start(&run);
    let short = next().await;
    let status = short.status.clone().unwrap();
    assert_eq!(status.reason, Some(Reason::InsufficientResources));
    assert_eq!(status.buildkitd_instance, None);
    // A write would wake the run at once, over and over.
    assert_eq!(next().await.metadata, short.metadata);

    // Another namespace's run takes the only slot.
    let mut other = world.queue_elsewhere().await;
    let limits = namespace_limits(&world.ctx, &world.namespace)
        .await
        .unwrap();
    let slot = slot_for(&world.ctx, &other, &mut decide::Turns::new(), &limits).await;
    assert_eq!(slot.unwrap().map_err(|refusal| refusal.message), Ok(()));
    other.metadata.name = Some("holds".to_owned());
    other.status = Some(BuildRunStatus {
        job_ref: Some("holds".to_owned()),
        ..BuildRunStatus::default()
    });
    write::create_once(&Api::all(world.ctx.client.clone()), &other)
        .await
        .unwrap();

    pods.delete(&pod, &DeleteParams::default()).await.unwrap();
    let starting = next().await.status.unwrap();
    assert_eq!(starting.reason, Some(Reason::BuildkitdStarting));
    assert_eq!(starting.buildkitd_instance, None);
    let queued = next().await.status.unwrap();
    assert_eq!(queued.reason, Some(Reason::QuotaExceeded));
}

#[tokio::test]
async fn a_run_keeps_its_slot_while_its_daemon_starts() {
    let world = World::in_memory().await;
    let run = world.startable_run().await;
    let admitted = world.start(&run).await;
    // It is the turn of the other namespace now.
    world.queue_elsewhere().await;
    let waits = world.start(&run).await.status.unwrap();
    assert_eq!(waits.reason, Some(Reason::BuildkitdStarting));
    assert_eq!(
        waits.buildkitd_instance,
        admitted.status.unwrap().buildkitd_instance
    );
}

#[tokio::test]
async fn a_full_cluster_still_counts_namespace_overrides() {
    let world = World::in_memory().await;
    let (build, mut run) = world.build_with_run().await;
    let ctx = &world.ctx;
    let owned = decide::owned(&build, &ctx.settings.default_registry).unwrap();
    let limits = namespace_limits(ctx, &world.namespace).await.unwrap();
    let mut status = BuildRunStatus::default();
    reserve(ctx, &mut run.clone(), &build, &owned, &limits, &mut status)
        .await
        .unwrap()
        .unwrap();
    world
        .api::<BuildRun>()
        .delete(&run.name_any(), &DeleteParams::default())
        .await
        .unwrap();
    run.metadata.name = Some("mine".to_owned());
    let mut other = run.clone();
    other.metadata.namespace = Some("team-b".to_owned());
    let api = Api::all(ctx.client.clone());
    write::create_once(&api, &other).await.unwrap();
    other.metadata.name = Some("busy".to_owned());
    other.status = Some(BuildRunStatus {
        job_ref: Some("busy".to_owned()),
        ..BuildRunStatus::default()
    });
    write::create_once(&api, &other).await.unwrap();
    let ns: Namespace = serde_json::from_value(json!({
        "metadata": {"name": "team-b", "annotations": { (annotations::MAX_CONCURRENT_BUILDS): "2" }}
    }))
    .unwrap();
    write::create_once(&Api::all(ctx.client.clone()), &ns)
        .await
        .unwrap();
    let error = reserve(ctx, &mut run, &build, &owned, &limits, &mut status)
        .await
        .unwrap()
        .unwrap_err();
    assert_eq!(
        error.message,
        "1 of the cluster's 1 builds are running, 1 wait ahead"
    );
}

#[tokio::test]
async fn a_failed_ref_change_cannot_schedule_the_previous_commit() {
    let world = World::in_memory().await;
    let mut build = world.create_build().await;
    build.spec.source.kind = serde_json::from_value(json!({
        "type": "git", "git": {
            "url": "https://example.org/app", "ref": "next",
            "credentialsRef": {"name": "missing"}
        }
    }))
    .unwrap();
    build.status = Some(BuildStatus {
        observed_generation: Some(0),
        source: SourceStatus {
            revision: Some("a".repeat(40)),
            git_ref: Some("refs/heads/main".to_owned()),
            resolved_time: Some(now()),
            ..SourceStatus::default()
        },
        ..BuildStatus::default()
    });
    let builds = world.api::<Build>();
    reconcile_build(Arc::new(build.clone()), Arc::clone(&world.ctx))
        .await
        .unwrap();
    let refreshed = builds.get(NAME).await.unwrap();
    build.metadata = refreshed.metadata;
    build.status = refreshed.status;
    reconcile_build(Arc::new(build), Arc::clone(&world.ctx))
        .await
        .unwrap();
    let status = builds.get(NAME).await.unwrap().status.unwrap();
    assert_eq!(status.last_run, None);
    assert!(
        status
            .conditions
            .iter()
            .any(|c| c.kind == ConditionType::SourceReady
                && c.reason == ConditionReason::CredentialsMissing.to_string())
    );
}

#[tokio::test]
async fn a_recreated_build_starts_its_own_run_for_the_same_revision() {
    let world = World::in_memory().await;
    let (_, old) = world.build_with_run().await;
    world.delete_build().await;
    world.build_goes().await;
    let new = world.create_build().await;
    reconcile_build(Arc::new(new.clone()), Arc::clone(&world.ctx))
        .await
        .unwrap();
    let status = world
        .api::<Build>()
        .get(NAME)
        .await
        .unwrap()
        .status
        .unwrap();
    let run = world
        .api::<BuildRun>()
        .get(&status.last_run.unwrap().name)
        .await
        .unwrap();
    assert_eq!(
        run.metadata.owner_references,
        new.controller_owner_ref(&()).map(|o| vec![o])
    );
    assert!(build_and_builder(&world.ctx, &old).await.unwrap().is_err());
}

#[tokio::test]
async fn the_run_recovers_a_lost_build_status_before_it_is_deleted() {
    let world = World::in_memory().await;
    let build = Arc::new(world.held_build().await);
    world.fault(
        Method::PATCH,
        &format!("builds/{NAME}/status"),
        Fault::Refuse,
    );
    assert!(
        reconcile_build(Arc::clone(&build), Arc::clone(&world.ctx))
            .await
            .is_err()
    );
    reconcile_build(build, Arc::clone(&world.ctx))
        .await
        .unwrap();
    let build = world.api::<Build>().get(NAME).await.unwrap();
    let run = &build
        .status
        .as_ref()
        .unwrap()
        .last_run
        .as_ref()
        .unwrap()
        .name;
    world
        .api::<BuildRun>()
        .delete(run, &DeleteParams::default())
        .await
        .unwrap();
    reconcile_build(Arc::new(build), Arc::clone(&world.ctx))
        .await
        .unwrap();
    assert!(world.runs().await.is_empty());
}

#[tokio::test]
async fn a_result_survives_an_outage_longer_than_the_ttl_and_a_failed_save() {
    use k8s_openapi::api::batch::v1::{JobCondition, JobSpec, JobStatus};
    use k8s_openapi::api::core::v1::{
        ContainerState, ContainerStateTerminated, ContainerStatus, PodStatus,
    };
    let world = World::in_memory().await;
    let (build, run) = world.build_with_run().await;
    let job = Job {
        metadata: ObjectMeta {
            name: run.metadata.name.clone(),
            owner_references: Some(vec![run.controller_owner_ref(&()).unwrap()]),
            ..ObjectMeta::default()
        },
        spec: Some(JobSpec::default()),
        status: Some(JobStatus {
            completion_time: Some(Time("2020-01-01T00:00:00Z".parse().unwrap())),
            conditions: Some(vec![JobCondition {
                type_: "Complete".into(),
                status: "True".into(),
                ..JobCondition::default()
            }]),
            ..JobStatus::default()
        }),
    };
    let jobs = world.api::<Job>();
    let Created::New(job) = write::create_once(&jobs, &job).await.unwrap() else {
        unreachable!()
    };
    let result = json!({"result":"succeeded","digest":digest('b'),"tags":["main"]});
    let pod = Pod {
        metadata: ObjectMeta {
            name: Some("finished".into()),
            owner_references: Some(vec![job.controller_owner_ref(&()).unwrap()]),
            labels: Some(BTreeMap::from([(
                "batch.kubernetes.io/controller-uid".into(),
                job.uid().unwrap(),
            )])),
            ..ObjectMeta::default()
        },
        status: Some(PodStatus {
            container_statuses: Some(vec![ContainerStatus {
                name: "build".into(),
                state: Some(ContainerState {
                    terminated: Some(ContainerStateTerminated {
                        message: Some(result.to_string()),
                        ..ContainerStateTerminated::default()
                    }),
                    ..ContainerState::default()
                }),
                ..ContainerStatus::default()
            }]),
            ..PodStatus::default()
        }),
        ..Pod::default()
    };
    write::create_once(&world.api(), &pod).await.unwrap();
    let name = run.name_any();
    let run = Arc::new(run);
    world.fault(
        Method::PATCH,
        &format!("buildruns/{name}/status"),
        Fault::Refuse,
    );
    assert!(
        reconcile_run(Arc::clone(&run), Arc::clone(&world.ctx))
            .await
            .is_err()
    );
    cancel_run(&world.ctx, &build, &name).await.unwrap();
    assert!(world.has_job(&run).await);
    assert_eq!(world.phase(&run).await, None);
    reconcile_run(run, Arc::clone(&world.ctx)).await.unwrap();
    let runs = world.api::<BuildRun>();
    let done = runs.get(&name).await.unwrap();
    assert_eq!(
        done.status.as_ref().unwrap().image_digest,
        Some(digest('b'))
    );
    assert_eq!(done.status.as_ref().unwrap().phase, Some(Phase::Succeeded));
    assert_eq!(done.status.as_ref().unwrap().job_ref.as_ref(), Some(&name));
    let action = reconcile_run(Arc::new(done.clone()), Arc::clone(&world.ctx))
        .await
        .unwrap();
    assert_ne!(action, Action::await_change());
    assert!(world.has_job(&done).await);
    let mut restarted = context(
        &world.ctx.client,
        &world.namespace,
        &world.ctx.settings.default_registry,
    );
    Arc::get_mut(&mut restarted).unwrap().settings.job_ttl = Duration::ZERO;
    reconcile_run(Arc::new(done.clone()), restarted)
        .await
        .unwrap();
    assert!(!world.has_job(&done).await);
    assert_eq!(runs.get(&name).await.unwrap().status, done.status);
}

#[tokio::test]
async fn credentials_belong_to_one_attempt() {
    let world = World::in_memory().await;
    let (_, run) = world.build_with_run().await;
    let name = format!("{}-registry", run.name_any());
    let config =
        |text: &[u8]| BTreeMap::from([(".dockerconfigjson".to_owned(), ByteString(text.to_vec()))]);
    let first = config(b"first");
    ensure_registry_secret(&world.ctx, &run, &name, first.clone())
        .await
        .unwrap();
    ensure_registry_secret(&world.ctx, &run, &name, config(b"second"))
        .await
        .unwrap();
    let saved = world.api::<Secret>().get(&name).await.unwrap();
    assert_eq!(saved.data, Some(first));
    let mut other = run;
    other.metadata.uid = Some("new".into());
    assert!(
        ensure_registry_secret(&world.ctx, &other, &name, config(b""))
            .await
            .is_err()
    );
}

#[test]
fn a_build_pod_wakes_its_run_in_the_same_namespace() {
    let mut pod = Pod::default();
    pod.metadata.namespace = Some("team-a".to_owned());
    assert_eq!(pod_run(&pod), None);
    pod.labels_mut()
        .insert(labels::BUILD_RUN.to_owned(), "api-a".into());
    assert_eq!(
        pod_run(&pod),
        Some(ObjectRef::new("api-a").within("team-a"))
    );
}

#[tokio::test]
async fn a_terminal_run_still_owes_its_github_status_after_restart() {
    let world = World::in_memory().await;
    let (mut build, run) = world.build_with_run().await;
    build.spec.source.kind = serde_json::from_value(json!({
        "type":"git", "git":{"url":"https://github.com/acme/api","ref":"main","githubApp":{"installationId":1}}
    })).unwrap();
    let runs = world.api::<BuildRun>();
    let pending = BuildRunStatus {
        phase: Some(Phase::Building),
        job_ref: run.metadata.name.clone(),
        spec_hash: Some(decide::spec_hash(&build)),
        ..BuildRunStatus::default()
    };
    let running = apply_run_status(&runs, &run, pending).await.unwrap();
    report_commits(&world.ctx, &build, &runs, &mut [running.clone()])
        .await
        .unwrap();
    cancel_run(&world.ctx, &build, &running.name_any())
        .await
        .unwrap();
    let mut done = runs.get(&run.name_any()).await.unwrap();
    let previous = done.status.clone();
    assert!(
        !report_commits(&world.ctx, &build, &runs, std::slice::from_mut(&mut done))
            .await
            .unwrap()
    );
    assert_eq!(done.status, previous);
    assert_eq!(
        done.status.as_ref().unwrap().github_status_pending,
        Some(CommitStatusTarget {
            installation_id: 1,
            repository: "github.com/acme/api".to_owned(),
        })
    );
    let next = create_run(
        &runs,
        &build,
        run.revision().unwrap(),
        None,
        Trigger::Manual,
        Some(&run.name_any()),
    )
    .await
    .unwrap();
    let new = apply_run_status(
        &runs,
        &next,
        BuildRunStatus {
            phase: Some(Phase::Succeeded),
            spec_hash: Some(decide::spec_hash(&build)),
            ..BuildRunStatus::default()
        },
    )
    .await
    .unwrap();
    let mut history = [done, new];
    for (run, at) in history.iter_mut().zip(["07:00", "07:01"]) {
        let created = format!("2026-10-22T{at}:00Z").parse().unwrap();
        run.metadata.creation_timestamp = Some(Time(created));
    }
    assert!(!decide::prune(&history, 0, "").contains(&run.name_any()));
    assert!(
        report_commits(&world.ctx, &build, &runs, &mut history)
            .await
            .unwrap()
    );
    assert!(decide::prune(&history, 0, "").contains(&run.name_any()));
}

#[tokio::test]
async fn an_attempt_of_the_same_commit_has_its_own_stable_name() {
    let world = World::in_memory().await;
    let (build, first) = world.build_with_run().await;
    let runs = world.api();
    let previous = first.name_any();
    let again = || {
        create_run(
            &runs,
            &build,
            first.revision().unwrap(),
            None,
            Trigger::Poll,
            Some(&previous),
        )
    };
    let next = again().await.unwrap();
    assert_ne!(first.uid(), next.uid());
    assert_eq!(next.uid(), again().await.unwrap().uid());
}

#[tokio::test]
async fn a_late_job_is_deleted_even_if_cancellation_already_reconciled() {
    let world = World::in_memory().await;
    let (build, run) = world.build_with_run().await;
    let name = run.name_any();
    cancel_run(&world.ctx, &build, &name).await.unwrap();
    let cancelled = Arc::new(world.api::<BuildRun>().get(&name).await.unwrap());
    reconcile_run(Arc::clone(&cancelled), Arc::clone(&world.ctx))
        .await
        .unwrap();

    world.create_job(&run, true).await;
    let result = job_created(
        &world.ctx,
        &run,
        BuildRunStatus::default(),
        "daemon",
        vec![],
    )
    .await;
    assert!(matches!(result, Err(ControllerError::Kube(kube::Error::Api(e))) if e.is_conflict()));
    assert_eq!(world.phase(&run).await, Some(Phase::Cancelled));
    reconcile_run(cancelled, Arc::clone(&world.ctx))
        .await
        .unwrap();
    assert!(!world.has_job(&run).await);
}

#[tokio::test]
async fn a_job_recorded_before_cancellation_is_deleted_immediately() {
    let world = World::in_memory().await;
    let (build, run) = world.build_with_run().await;
    world.create_job(&run, true).await;
    job_created(
        &world.ctx,
        &run,
        BuildRunStatus::default(),
        "daemon",
        vec![],
    )
    .await
    .unwrap();
    cancel_run(&world.ctx, &build, &run.name_any())
        .await
        .unwrap();
    assert_eq!(world.phase(&run).await, Some(Phase::Cancelled));
    assert!(!world.has_job(&run).await);
}

#[tokio::test]
async fn a_restart_deletes_an_overdue_job_but_leaves_another_owners_job() {
    let world = World::in_memory().await;
    let (_, run) = world.build_with_run().await;
    world.create_job(&run, true).await;
    let runs = world.api::<BuildRun>();
    apply_run_status(
        &runs,
        &run,
        BuildRunStatus {
            phase: Some(Phase::Failed),
            completion_time: Some("2020-01-01T00:00:00Z".parse().unwrap()),
            ..BuildRunStatus::default()
        },
    )
    .await
    .unwrap();
    let restarted = context(
        &world.ctx.client,
        &world.namespace,
        &world.ctx.settings.default_registry,
    );
    let done = Arc::new(runs.get(&run.name_any()).await.unwrap());
    reconcile_run(Arc::clone(&done), Arc::clone(&restarted))
        .await
        .unwrap();
    assert!(!world.has_job(&run).await);
    world.create_job(&run, false).await;
    reconcile_run(done, restarted).await.unwrap();
    assert!(world.has_job(&run).await);
}

#[tokio::test]
async fn a_saved_result_without_a_completion_time_releases_the_job() {
    let world = World::in_memory().await;
    let (_, run) = world.build_with_run().await;
    world.create_job(&run, true).await;
    let done = apply_run_status(
        &world.api(),
        &run,
        BuildRunStatus {
            phase: Some(Phase::Succeeded),
            ..BuildRunStatus::default()
        },
    )
    .await
    .unwrap();
    reconcile_run(Arc::new(done), Arc::clone(&world.ctx))
        .await
        .unwrap();
    assert!(!world.has_job(&run).await);
}

#[tokio::test]
async fn a_pending_run_remembers_its_job_after_a_restart() {
    let world = World::in_memory().await;
    let (_, run) = world.build_with_run().await;
    let runs = world.api::<BuildRun>();
    let pending = BuildRunStatus {
        phase: Some(Phase::Pending),
        buildkitd_instance: Some("buildkitd-team-a-0".to_owned()),
        ..BuildRunStatus::default()
    };
    apply_run_status(&runs, &run, pending).await.unwrap();
    world.create_job(&run, true).await;
    let run = runs.get(&run.name_any()).await.unwrap();
    let name = run.name_any();
    reconcile_run(Arc::new(run), Arc::clone(&world.ctx))
        .await
        .unwrap();
    let adopted = runs.get(&name).await.unwrap();
    assert!(world.has_job(&adopted).await);
    assert_eq!(
        adopted.status.as_ref().unwrap().job_ref.as_deref(),
        Some(name.as_str())
    );
    world
        .api::<Job>()
        .delete(&name, &DeleteParams::default())
        .await
        .unwrap();
    reconcile_run(Arc::new(adopted), Arc::clone(&world.ctx))
        .await
        .unwrap();
    assert_eq!(
        runs.get(&name).await.unwrap().status.unwrap().phase,
        Some(Phase::Cancelled)
    );
}

#[tokio::test]
async fn a_run_that_finished_since_the_list_keeps_its_result() {
    let world = World::in_memory().await;
    let (build, run) = world.build_with_run().await;
    let succeeded = BuildRunStatus {
        phase: Some(Phase::Succeeded),
        ..BuildRunStatus::default()
    };
    apply_run_status(&world.api(), &run, succeeded)
        .await
        .unwrap();
    cancel_run(&world.ctx, &build, &run.name_any())
        .await
        .unwrap();
    assert_eq!(world.phase(&run).await, Some(Phase::Succeeded));
}

#[tokio::test]
async fn a_stale_build_cannot_write_the_status_of_its_replacement() {
    let world = World::in_memory().await;
    let old = world.create_build().await;
    world.delete_build().await;
    let new = world.create_build().await;
    let result = reconcile_build(Arc::new(old), Arc::clone(&world.ctx)).await;
    assert!(matches!(result, Err(ControllerError::Kube(kube::Error::Api(e))) if e.is_conflict()));
    assert_eq!(
        world.api::<Build>().get(NAME).await.unwrap().status,
        new.status
    );
}

#[tokio::test]
async fn pruning_waits_until_the_build_records_its_newest_attempt() {
    let world = World::in_memory().await;
    let mut build = world.held_build().await;
    build.spec.history_limit = Some(1);
    let runs = world.api::<BuildRun>();
    let old = create_run(&runs, &build, &digest('b'), None, Trigger::Poll, None)
        .await
        .unwrap();
    let new = create_run(
        &runs,
        &build,
        &digest('a'),
        None,
        Trigger::Poll,
        Some("first"),
    )
    .await
    .unwrap();
    for (run, at) in [
        (&old, "2026-10-22T07:00:00Z"),
        (&new, "2026-10-22T07:01:00Z"),
    ] {
        let mut failed = run_failed(Reason::BuildFailed, "build failed".to_owned());
        failed.completion_time = Some(at.parse().unwrap());
        apply_run_status(&runs, run, failed).await.unwrap();
    }
    build.status = Some(BuildStatus {
        last_run: Some(LastRun {
            name: old.name_any(),
            revision: old.spec.revision.clone(),
            time: None,
            spec_hash: Some(decide::spec_hash(&build)),
        }),
        ..BuildStatus::default()
    });
    let build = Arc::new(build);
    world.fault(
        Method::PATCH,
        &format!("builds/{NAME}/status"),
        Fault::Refuse,
    );
    assert!(
        reconcile_build(Arc::clone(&build), Arc::clone(&world.ctx))
            .await
            .is_err()
    );
    reconcile_build(build, Arc::clone(&world.ctx))
        .await
        .unwrap();
    let status = world
        .api::<Build>()
        .get(NAME)
        .await
        .unwrap()
        .status
        .unwrap();
    assert_eq!(status.last_run.unwrap().name, new.name_any());
    assert!(runs.get_opt(&old.name_any()).await.unwrap().is_none());
}

/// A `BuildRun` a person made without a revision.
async fn ask(world: &World) -> BuildRun {
    let run: BuildRun = serde_json::from_value(json!({
        "apiVersion": "builder.zeabur.com/v1alpha1", "kind": "BuildRun",
        "metadata": {"name": "again", "namespace": world.namespace},
        "spec": {"buildRef": NAME, "cachePolicy": "Ignore"}
    }))
    .unwrap();
    match write::create_once(&world.api(), &run).await.unwrap() {
        Created::New(run) => run,
        Created::Exists => panic!("the run exists"),
    }
}

async fn reconciled(world: &World) -> BuildRunStatus {
    let runs = world.api::<BuildRun>();
    let run = runs.get("again").await.unwrap();
    reconcile_run(Arc::new(run), Arc::clone(&world.ctx))
        .await
        .unwrap();
    runs.get("again").await.unwrap().status.unwrap()
}

#[tokio::test]
async fn a_run_builds_the_archive_uploaded_for_it_and_nothing_else_starts() {
    let world = World::in_memory().await;
    world.create_build().await;
    let run = ask(&world).await;

    // The cluster has no slot left, so the run waits with what it found.
    let mut busy = run.clone();
    busy.metadata = ObjectMeta {
        name: Some("busy".to_owned()),
        namespace: Some("team-b".to_owned()),
        ..ObjectMeta::default()
    };
    busy.status = Some(BuildRunStatus {
        job_ref: Some("busy".to_owned()),
        ..BuildRunStatus::default()
    });
    write::create_once(&Api::all(world.ctx.client.clone()), &busy)
        .await
        .unwrap();

    let waits = reconciled(&world).await;
    assert_eq!(waits.reason, Some(Reason::WaitingForUpload));
    let upload = waits.upload.clone().unwrap();
    let repository = format!("{}/source", world.repository());
    let archive = format!("{repository}:{}", run.metadata.uid.as_ref().unwrap());
    assert!(upload.image.ends_with(&format!("/{archive}")));
    let secrets = world.api::<Secret>();
    let secret = secrets.get(&upload.secret_name).await.unwrap();
    assert_eq!(secret.owner_references()[0].name, "again");

    // It keeps its token while it waits, and no other run starts.
    assert_eq!(reconciled(&world).await, waits);
    assert_eq!(secrets.get(&upload.secret_name).await.unwrap(), secret);
    let build = world.build().await.unwrap();
    assert!(decide::is_held(&build), "the archive outlives the Build");
    reconcile_build(Arc::new(build), Arc::clone(&world.ctx))
        .await
        .unwrap();
    assert_eq!(world.runs().await.len(), 1);

    lock(&world.images).insert(archive.clone());
    let found = zeabur_builder_core::archive::sha256(archive.as_bytes());
    let status = reconciled(&world).await;
    assert_eq!(status.reason, Some(Reason::QuotaExceeded));
    assert_eq!(status.source.unwrap().revision, found);

    // Other settings build the same archive, whatever the registry has by then.
    let changed = json!({"spec": {"output": {"extraTags": ["latest"]}}});
    let build = world
        .api::<Build>()
        .patch(NAME, &PatchParams::default(), &Patch::Merge(changed))
        .await
        .unwrap();
    lock(&world.images).clear();
    let status = reconciled(&world).await;
    assert_eq!(status.source.unwrap().revision, found);
    assert_eq!(status.spec_hash, Some(decide::spec_hash(&build)));

    let build = world.api::<Build>().get(NAME).await.unwrap();
    reconcile_build(Arc::new(build), Arc::clone(&world.ctx))
        .await
        .unwrap();
    assert_eq!(world.runs().await.len(), 1);
    let build = world.api::<Build>().get(NAME).await.unwrap();
    let status = build.status.unwrap();
    assert_eq!(status.source.revision.as_ref(), Some(&found));
    assert_eq!(status.source.last_attempt.unwrap().revision, found);
    assert_eq!(status.last_run.unwrap().name, "again");
}

#[tokio::test]
async fn a_run_fails_when_its_upload_token_expires() {
    let world = World::in_memory().await;
    world.create_build().await;
    ask(&world).await;
    let mut status = reconciled(&world).await;
    let run = world.api::<BuildRun>().get("again").await.unwrap();
    status.upload.as_mut().unwrap().expiration_time = Timestamp::UNIX_EPOCH;
    apply_status(&world.api(), &run, &status).await.unwrap();

    let status = reconciled(&world).await;
    assert_eq!(status.phase, Some(Phase::Failed));
    assert_eq!(status.reason, Some(Reason::SourceFailed));
}
