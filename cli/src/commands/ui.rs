use anyhow::{bail, Context, Result};
use axiom_build::core::extension_source::SourceBuildOptions;
use axiom_build::core::typescript_source::build_source_extension;
use axiom_extension_host::HostProfile;
use axiom_lib::ui_contract::{verify_locked_artifact_bytes, UiOperationKind};
use axiom_lib::{extension_workflow::load_verified_extension_target, package::PackageTarget};
#[cfg(test)]
use axiom_ui::compile_ui_source;
use axiom_ui::{
    capability_registry::{
        phase2_capability_registry, AcoreSupportStatus, CapabilityKind,
        PHASE2_CAPABILITY_REGISTRY_SHA256, PHASE2_CAPABILITY_REGISTRY_VERSION,
        PHASE2_LYNX_UI_NPM_INTEGRITY, PHASE2_LYNX_UI_PACKAGE, PHASE2_LYNX_UI_SOURCE_COMMIT,
        PHASE2_LYNX_UI_VERSION, PHASE2_PINNED_LYNX_COMMIT,
    },
    compact_semantic_context, compile_ui_source_at_path,
    frontend_toolchain::{self, FrontendMetadata, HostCompatibility},
    native_reload_directive, HotReloadEvent, HotReloadOutcome, NativeReloadDirective,
    SafeEditStatus, UiActionStep, UiCompilation, UiCompileOptions, UiDevelopmentSession, UiTarget,
    VirtualReactLynxBuild,
};
use axum::{
    body::Body,
    extract::{Path as AxumPath, State},
    http::{header, Response, StatusCode},
    response::{sse::Event as SseEvent, IntoResponse, Sse},
    routing::{get, post},
    Json, Router,
};
use base64::{engine::general_purpose::STANDARD as BASE64, Engine as _};
use clap::ValueEnum;
use dialoguer::{theme::ColorfulTheme, Confirm};
use ed25519_dalek::{Signature, Verifier, VerifyingKey};
use futures::StreamExt;
use indicatif::{ProgressBar, ProgressStyle};
use notify::{RecommendedWatcher, RecursiveMode, Watcher};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::io::IsTerminal;
use std::io::Write;
use std::path::{Component, Path, PathBuf};
use std::process::{Command, Output};
use std::sync::{Arc, RwLock};
use std::time::{Duration, Instant};
use tokio::sync::{broadcast, mpsc};

#[path = "ui_host_lifecycle.rs"]
mod host_lifecycle;

const UI_HOST_GITHUB_REPOSITORY: &str = "AxiomCore/AxiomCore";
const UI_HOST_RELEASE_TAG_PREFIX: &str = "ui-host-v";
// Exact pin data and complete npm inputs are generated from the host authority.
include!("ui_toolchain.generated.rs");
// The generated pin records these for provenance only; naming them here keeps dead_code quiet.
const _: [&str; 3] = [LYNX_UI_VERSION, LYNX_UI_SOURCE_COMMIT, LYNX_UI_NPM_INTEGRITY];
// This is a public Ed25519 verification key, not a signing secret. Releases
// from the fixed Axiom-owned repository must verify with this key before an
// archive reaches the local host cache. An environment override supports a
// deliberate future key rotation in controlled environments.
const UI_HOST_RELEASE_PUBLIC_KEY_HEX: &str =
    "85f0729ca36ada0ef648b08e0284085bf08815b1a291e926e2df555b1bf3a721";

// Appended only to the interactive development server's in-memory Web host
// asset when a live Inspector connection exists. The signed host archive and
// every packaged/release application remain byte-for-byte free of picker code.
const WEB_INSPECTOR_DEVELOPMENT_SOURCE: &str = r#"

// Axiom Inspector development instrumentation (not present in release assets).
(() => {
  let started = false, sequence = 0, command = 0, lastTrace = null;
  const revisions = new Map();
  let overlay;
  const valueShape = value => value == null ? 'null' : Array.isArray(value) ? `list:${value.length}` : typeof value === 'string' ? `string:${value.length}` : typeof value;
  const api = (path, body) => {
    const config = model?.runtimeConfig?.inspector;
    if (!config?.enabled) return Promise.resolve(null);
    const url = `${config.endpoint}${path}${path.includes('?') ? '&' : '?'}token=${encodeURIComponent(config.token)}`;
    return fetch(url, body === undefined ? { cache: 'no-store' } : {
      method: 'POST', headers: { 'content-type': 'application/json' }, body: JSON.stringify(body),
    }).then(async response => {
      if (!response.ok) throw new Error((await response.json().catch(() => ({}))).error || `Inspector ${response.status}`);
      return response.json();
    });
  };
  const sessionId = `web-${crypto.randomUUID()}`;
  const findNode = id => {
    const visit = nodes => {
      for (const node of nodes || []) {
        if (node.semanticId?.value === id) return node;
        const nested = visit(node.children) || visit(node.elseChildren) || (node.elseIf || []).map(branch => visit(branch.children)).find(Boolean);
        if (nested) return nested;
      }
    };
    for (const page of model?.ir?.pages || []) { const found = visit(page.view); if (found) return { node: found, page }; }
    for (const component of model?.ir?.components || []) { const found = visit(component.view); if (found) return { node: found, component }; }
    return {};
  };
  const stateDependencies = (found, page) => {
    const text = JSON.stringify(found || {});
    return [
      ...(page?.states || []).filter(state => new RegExp(`\\b${state.name}\\b`).test(text)).map(state => state.semanticId?.value || state.name),
      ...(page?.operations || []).filter(operation => new RegExp(`\\b${operation.name}\\b`).test(text)).map(operation => `${operation.name}.pending`),
    ].sort();
  };
  const highlight = element => {
    if (!element) return;
    overlay ||= Object.assign(document.createElement('div'), { id: 'axiom-inspector-highlight' });
    if (!overlay.isConnected) document.body.append(overlay);
    const rect = element.getBoundingClientRect();
    Object.assign(overlay.style, { position:'fixed', pointerEvents:'none', zIndex:'2147483647', border:'2px solid #c9ff68', background:'rgba(201,255,104,.10)', left:`${rect.left}px`, top:`${rect.top}px`, width:`${rect.width}px`, height:`${rect.height}px`, borderRadius:'4px', boxSizing:'border-box' });
  };
  const select = (element, reason='pointer') => {
    const config = model?.runtimeConfig?.inspector;
    if (!config?.enabled) return;
    const semanticId = element?.dataset?.axiomId;
    if (!semanticId) return;
    const { node, page } = findNode(semanticId);
    const rect = element.getBoundingClientRect();
    highlight(element);
    api('/api/v1/live/selection', {
      format:'axiom-inspector-selection/v1', sessionId, target:'web', graphRevision:config.graphRevision,
      sequence:++sequence, semanticId, componentSemanticId:element.closest('[data-axiom-component]')?.dataset?.axiomComponent || null,
      reason, traceId:lastTrace, redacted:true,
      presentation:{ disabled:Boolean(element.disabled || element.getAttribute('aria-disabled') === 'true'), visible:Boolean(element.getClientRects().length), focused:document.activeElement === element, valueShape:valueShape(element.value), role:element.getAttribute('role') || element.tagName.toLowerCase(), accessibilityLabel:element.getAttribute('aria-label') || '', viewport:root.dataset.axiomViewport || '', bounds:{x:Math.round(rect.x),y:Math.round(rect.y),width:Math.round(rect.width),height:Math.round(rect.height)}, classes:[...element.classList].sort() },
      stateDependencies:stateDependencies(node, page),
    }).catch(error => diagnostic('WEB_INSPECTOR', error.message, 'warning'));
  };
  const install = async () => {
    if (started || !model?.runtimeConfig?.inspector?.enabled || model.hotReload !== true) return;
    started = true;
    const config = model.runtimeConfig.inspector;
    await api('/api/v1/live/handshake', { format:'axiom-inspector-handshake/v1', sessionId, target:'web', graphRevision:config.graphRevision, host:config.host, hostVersion:config.hostVersion, development:true });
    addEventListener('click', event => { if (event.altKey) { event.preventDefault(); event.stopImmediatePropagation(); select(event.target.closest?.('[data-axiom-id]')); } }, true);
    setInterval(async () => {
      const value = await api(`/api/v1/live/commands?target=web&sessionId=${encodeURIComponent(sessionId)}&after=${command}`).catch(() => null);
      for (const item of value?.commands || []) { command = Math.max(command, item.id); if (item.kind === 'highlight') highlight([...document.querySelectorAll('[data-axiom-id]')].find(element => element.dataset.axiomId === item.semanticId)); if (item.kind === 'clear-highlight') overlay?.remove(); }
    }, 500);
  };
  const causal = (traceId, kind, semanticId, parentSemanticId, outcome) => {
    const config = model?.runtimeConfig?.inspector;
    if (!config?.enabled) return Promise.resolve(null);
    return api('/api/v1/live/causal', { format:'axiom-inspector-causal-event/v1', sessionId, target:'web', graphRevision:config.graphRevision, sequence:++sequence, traceId, kind, semanticId:semanticId || 'ui:unknown', parentSemanticId:parentSemanticId || null, outcome, redacted:true }).catch(() => {});
  };
  globalThis.__axiomInspector = {
    observation(trace) { const kind = trace.kind.startsWith('operation.') ? (trace.operationKind==='mutation'?'mutation':'query') : trace.kind.startsWith('state.') ? 'state-patch' : trace.kind.startsWith('action.') ? 'action' : 'rerender'; return causal(lastTrace || `owner:${trace.ownerGeneration}`,kind,trace.semanticId,null,trace.operationKind ? `${trace.operationKind}:${trace.kind}` : trace.kind); },
    actionStarted(id) { lastTrace = `${id || 'action'}:${Date.now()}:${sequence + 1}`; causal(lastTrace, 'user-event', id, null, 'observed'); causal(lastTrace, 'action', id, id, 'started'); return lastTrace; },
    effect(traceId, kind, semanticId, parentSemanticId) { causal(traceId, kind === 'stream' ? 'query' : kind, semanticId, parentSemanticId, 'started'); },
    actionCompleted(traceId, id) { causal(traceId, 'rerender', id, id, 'completed'); },
    stateChanged(traceId, writerSemanticId, stateName, before, after) {
      const config = model?.runtimeConfig?.inspector;
      if (!config?.enabled) return;
      const path = state => state.scope ? `${state.scope}.${state.name}` : state.name;
      const page = model.ir.pages.find(candidate => (candidate.states || []).some(state => path(state) === stateName));
      const state = page?.states?.find(candidate => path(candidate) === stateName);
      const stateId = state?.semanticId?.value || stateName;
      const prior = revisions.get(stateId) || 0, next = prior + 1; revisions.set(stateId, next);
      api('/api/v1/live/state', { format:'axiom-inspector-state-event/v1', sessionId, target:'web', graphRevision:config.graphRevision, sequence:++sequence, stateSemanticId:stateId, revisionBefore:prior, revisionAfter:next, writerSemanticId:writerSemanticId || 'ui:unknown', authorized:true, validated:true, decision:'applied', traceId, changedPaths:[stateName], redacted:true }).catch(() => {});
      causal(traceId, 'state-patch', stateId, writerSemanticId, 'applied');
    },
  };
  const timer = setInterval(() => { if (model?.runtimeConfig?.inspector) { clearInterval(timer); install().catch(error => diagnostic('WEB_INSPECTOR', error.message, 'warning')); } }, 25);
})();
"#;

const NATIVE_INSPECTOR_DEVELOPMENT_SOURCE: &str = r#"

// Axiom Inspector development instrumentation (not present in release bundles).
type AxiomInspectorConfig = { enabled: boolean; endpoint: string; token: string; graphRevision: string; target: 'android' | 'ios'; host: string; hostVersion: string };
type AxiomInspectorEvent = { target?: { dataset?: Record<string, string> }; currentTarget?: { dataset?: Record<string, string> }; detail?: Record<string, unknown> };
let axiomInspectorSequence = 0;
const axiomInspectorSession = `${runtimeConfig.inspector?.target || 'native'}-${Date.now()}-${Math.floor(Math.random() * 1000000)}`;
function axiomInspectorRequest(path: string, body?: unknown): Promise<any> {
  const config = runtimeConfig.inspector as AxiomInspectorConfig | undefined;
  if (!config?.enabled) return Promise.resolve(null);
  const separator = path.includes('?') ? '&' : '?';
  return lynx.fetch(`${config.endpoint}${path}${separator}token=${encodeURIComponent(config.token)}`, body === undefined ? {} : { method: 'POST', headers: { 'content-type': 'application/json' }, body: JSON.stringify(body) }).then((response: any) => {
    if (!response.ok) throw new Error(`AXIOM_INSPECTOR_${response.status}`);
    return response.json();
  });
}
(globalThis as any).__axiomInspector = { observation(trace: any) { const config=runtimeConfig.inspector as AxiomInspectorConfig | undefined;if(!config?.enabled)return;const kind=trace.kind.startsWith('operation.')?(trace.operationKind==='mutation'?'mutation':'query'):trace.kind.startsWith('state.')?'state-patch':trace.kind.startsWith('action.')?'action':'rerender';void axiomInspectorRequest('/api/v1/live/causal',{format:'axiom-inspector-causal-event/v1',sessionId:axiomInspectorSession,target:config.target,graphRevision:config.graphRevision,sequence:++axiomInspectorSequence,traceId:`owner:${trace.ownerGeneration}`,kind,semanticId:trace.semanticId || 'ui:unknown',parentSemanticId:null,outcome:trace.operationKind ? `${trace.operationKind}:${trace.kind}` : trace.kind,redacted:true}).catch(()=>{}); } };
export function AxiomInspectorRoot({ children }: { children: unknown }) {
  const config = runtimeConfig.inspector as AxiomInspectorConfig;
  const [selected, setSelected] = useState<string>('');
  const command = useRef<number>(0);
  useEffect(() => {
    axiomInspectorRequest('/api/v1/live/handshake', { format:'axiom-inspector-handshake/v1', sessionId:axiomInspectorSession, target:config.target, graphRevision:config.graphRevision, host:config.host, hostVersion:config.hostVersion, development:true }).catch(() => {});
    const timer = setInterval(() => {
      axiomInspectorRequest(`/api/v1/live/commands?target=${config.target}&sessionId=${encodeURIComponent(axiomInspectorSession)}&after=${command.current}`).then(value => {
        for (const item of value?.commands || []) { command.current = Math.max(command.current, item.id); if (item.kind === 'highlight') setSelected(item.semanticId || ''); if (item.kind === 'clear-highlight') setSelected(''); }
      }).catch(() => {});
    }, 500);
    return () => clearInterval(timer);
  }, []);
  const pick = (event: AxiomInspectorEvent) => {
    const semanticId = event.target?.dataset?.axiomId || event.currentTarget?.dataset?.axiomId || String(event.detail?.semanticId || '');
    if (!semanticId) return;
    setSelected(semanticId);
    axiomInspectorRequest('/api/v1/live/selection', { format:'axiom-inspector-selection/v1', sessionId:axiomInspectorSession, target:config.target, graphRevision:config.graphRevision, sequence:++axiomInspectorSequence, semanticId, reason:'long-press', presentation:{ visible:true, viewport:axiomViewportClass(), role:'native-semantic-element', valueShape:'redacted' }, stateDependencies:[], redacted:true }).catch(() => {});
  };
  return <view className="axiom-inspector-root" bindlongpress={pick}>{children}{selected ? <view className="axiom-inspector-highlight"><text className="axiom-inspector-highlight-label">Inspecting {selected}</text></view> : null}</view>;
}
"#;

#[derive(Debug, Clone, ValueEnum)]
pub enum UiInspectView {
    Ir,
    Lowered,
    Facade,
    Context,
    /// Trace source-level extension imports through their exact action
    /// bindings without executing a guest module.
    Extensions,
}

#[derive(Debug, Clone, Copy, ValueEnum)]
pub enum UiCapabilityKind {
    Element,
    Component,
    Property,
    AtRule,
    Datatype,
    Selector,
}

impl From<UiCapabilityKind> for CapabilityKind {
    fn from(value: UiCapabilityKind) -> Self {
        match value {
            UiCapabilityKind::Element => Self::Element,
            UiCapabilityKind::Component => Self::Component,
            UiCapabilityKind::Property => Self::Property,
            UiCapabilityKind::AtRule => Self::AtRule,
            UiCapabilityKind::Datatype => Self::Datatype,
            UiCapabilityKind::Selector => Self::Selector,
        }
    }
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct UiDoctorReport {
    format: &'static str,
    target: String,
    compiler: &'static str,
    virtual_graph: &'static str,
    native_host: &'static str,
    ready_for_native_run: bool,
    diagnostic_code: &'static str,
    remediation: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    runtime_abi_version: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    runtime_module_version: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    runtime_facade_protocol_version: Option<u32>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct UiHostInstallation {
    format: String,
    target: String,
    host_root: PathBuf,
    #[serde(default)]
    artifact: Option<UiHostArtifact>,
    delivery_adapter_ready: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    toolchain: Option<FrontendMetadata>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    compatibility: Option<HostCompatibility>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct UiHostArtifact {
    version: String,
    variant: String,
    file: String,
    sha256: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum IosDeliveryMode {
    StatePreservingPatch,
    StateResetTemplate,
}

impl IosDeliveryMode {
    fn as_protocol_value(self) -> &'static str {
        match self {
            Self::StatePreservingPatch => "state_preserving_patch",
            Self::StateResetTemplate => "state_reset_template",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum IosDeliveryAcknowledgement {
    AppliedStatePreserved,
    AppliedStateReset { reason: String },
}

#[derive(Debug, Clone)]
enum NativeDiagnosticSource {
    Ios(PathBuf),
    Android(String),
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct NativeUiDiagnostic {
    id: u64,
    sequence: u64,
    graph_revision: String,
    severity: String,
    code: String,
    message: String,
    #[serde(default)]
    suggestion: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct NativeUiDiagnosticEnvelope {
    format: String,
    diagnostics: Vec<NativeUiDiagnostic>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct UiHostReleaseManifest {
    format: String,
    version: String,
    assets: Vec<UiHostReleaseAsset>,
    #[serde(default)]
    engine: Option<UiHostEngine>,
    #[serde(default)]
    toolchain: Option<FrontendMetadata>,
    #[serde(default)]
    lynx_qualification: Option<serde_json::Value>,
}

#[derive(Debug, Deserialize)]
struct UiHostEngine {
    commit: String,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct UiHostReleaseAsset {
    target: String,
    variant: String,
    file: String,
    sha256: String,
    #[serde(default)]
    compatibility: Option<HostCompatibility>,
}

#[derive(Debug, Deserialize)]
struct GitHubRelease {
    tag_name: String,
    draft: bool,
    prerelease: bool,
    assets: Vec<GitHubReleaseAsset>,
}

#[derive(Debug, Deserialize)]
struct GitHubReleaseAsset {
    name: String,
    browser_download_url: String,
}

fn ui_host_release_version(tag: &str) -> Option<[u64; 3]> {
    let text = tag.strip_prefix(UI_HOST_RELEASE_TAG_PREFIX)?;
    if text.split('.').any(|part| {
        part.is_empty()
            || !part.bytes().all(|byte| byte.is_ascii_digit())
            || part.len() > 1 && part.starts_with('0')
    }) {
        return None;
    }
    let mut parts = text.split('.');
    let version = [
        parts.next()?.parse().ok()?,
        parts.next()?.parse().ok()?,
        parts.next()?.parse().ok()?,
    ];
    parts.next().is_none().then_some(version)
}

async fn ui_host_releases(client: &reqwest::Client) -> Result<Vec<GitHubRelease>> {
    let mut available = Vec::new();
    for page in 1..=20 {
        let response = client
            .get(format!(
                "https://api.github.com/repos/{UI_HOST_GITHUB_REPOSITORY}/releases?per_page=100&page={page}"
            ))
            .send()
            .await
            .context("cannot reach the public AxiomCore release service")?;
        let releases: Vec<GitHubRelease> = response
            .error_for_status()
            .context("cannot list public AxiomCore releases")?
            .json()
            .await
            .context("AxiomCore release metadata is invalid")?;
        let count = releases.len();
        for release in releases {
            if !release.draft
                && !release.prerelease
                && ui_host_release_version(&release.tag_name).is_some()
            {
                available.push(release);
            }
        }
        if count < 100 {
            break;
        }
        if page == 20 {
            bail!("too many AxiomCore releases to locate the latest UI Host safely");
        }
    }
    available.sort_by_key(|release| std::cmp::Reverse(ui_host_release_version(&release.tag_name)));
    Ok(available)
}

async fn signed_ui_host_metadata(
    client: &reqwest::Client,
    release: &GitHubRelease,
    target: UiTarget,
) -> Result<(PathBuf, UiHostReleaseManifest)> {
    if release.draft || release.prerelease || ui_host_release_version(&release.tag_name).is_none() {
        bail!("AXIOM_UI_HOST_RELEASE_INVALID: select a published stable host tag");
    }
    let directory = ui_host_record_path(target)?
        .parent()
        .context("host record has no parent")?
        .join("downloads")
        .join(&release.tag_name);
    std::fs::create_dir_all(&directory)?;
    let temporary = tempfile::Builder::new()
        .prefix(".metadata-")
        .tempdir_in(&directory)?;
    let path = temporary.path().join("host-manifest.json");
    for name in ["host-manifest.json", "host-manifest.json.sig"] {
        let asset = release
            .assets
            .iter()
            .find(|asset| asset.name == name)
            .with_context(|| format!("{} is missing {name}", release.tag_name))?;
        std::fs::write(
            temporary.path().join(name),
            download_release_asset(client, asset).await?,
        )?;
    }
    verify_release_manifest_signature(&path)?;
    let manifest: UiHostReleaseManifest = serde_json::from_slice(&std::fs::read(&path)?)?;
    if ui_host_release_version(&release.tag_name)
        != ui_host_release_version(&format!("{UI_HOST_RELEASE_TAG_PREFIX}{}", manifest.version))
    {
        bail!(
            "AXIOM_UI_HOST_RELEASE_CHANGED: signed manifest version differs from its published tag"
        );
    }
    for name in ["host-manifest.json", "host-manifest.json.sig"] {
        let saved = directory.join(name);
        if saved.exists() && std::fs::read(&saved)? != std::fs::read(temporary.path().join(name))? {
            bail!("AXIOM_UI_HOST_RELEASE_CHANGED: previously observed signed metadata changed");
        }
        if !saved.exists() {
            std::fs::copy(temporary.path().join(name), &saved)?;
        }
    }
    Ok((directory.join("host-manifest.json"), manifest))
}

async fn compatible_ui_host_release(
    client: &reqwest::Client,
    target: UiTarget,
    variant: Option<&str>,
) -> Result<GitHubRelease> {
    let mut rejected = Vec::new();
    for release in ui_host_releases(client).await? {
        if host_lifecycle::is_quarantined(
            target,
            release
                .tag_name
                .trim_start_matches(UI_HOST_RELEASE_TAG_PREFIX),
        )? {
            rejected.push(release.tag_name);
            continue;
        }
        let (_, manifest) = signed_ui_host_metadata(client, &release, target)
            .await
            .with_context(|| {
                format!(
                    "AXIOM_UI_HOST_RELEASE_UNVERIFIED: {} metadata could not be authenticated",
                    release.tag_name
                )
            })?;
        if manifest.lynx_qualification.is_none()
            || !version_at_least(&manifest.version, host_protocol_minimum(target))
        {
            rejected.push(release.tag_name);
            continue;
        }
        match select_release_asset(&manifest, target, variant, true) {
            Ok(_) => return Ok(release),
            Err(_) => rejected.push(release.tag_name),
        }
    }
    bail!("LYNX_BUNDLE_INCOMPATIBLE: no qualified signed {} host supports this CLI's toolchain {} and IR/helpers. Reviewed {} release(s). Select an exact compatible --version or install its matching CLI; published hosts are at https://github.com/{UI_HOST_GITHUB_REPOSITORY}/releases",target.as_str(),frontend_toolchain::supported_metadata().frontend_toolchain_id,rejected.len())
}

fn ui_host_spinner(message: impl Into<String>) -> ProgressBar {
    let progress = if std::io::stderr().is_terminal() {
        ProgressBar::new_spinner()
    } else {
        ProgressBar::hidden()
    };
    progress.set_style(
        ProgressStyle::with_template("{spinner:.cyan} {msg}")
            .expect("valid UI Host spinner template"),
    );
    progress.set_message(message.into());
    progress.enable_steady_tick(Duration::from_millis(100));
    progress
}

fn ui_host_download_progress(asset_name: &str, content_length: Option<u64>) -> ProgressBar {
    let progress = match content_length {
        Some(total) if std::io::stderr().is_terminal() => ProgressBar::new(total),
        Some(_) => ProgressBar::hidden(),
        None => ui_host_spinner(format!("Downloading {asset_name}...")),
    };
    if content_length.is_some() && std::io::stderr().is_terminal() {
        progress.set_style(
            ProgressStyle::with_template(
                "{spinner:.cyan} {msg} [{bar:40.cyan/blue}] {bytes}/{total_bytes} ({eta})",
            )
            .expect("valid UI Host download progress template")
            .progress_chars("=> "),
        );
        progress.set_message(format!("Downloading {asset_name}"));
        progress.enable_steady_tick(Duration::from_millis(100));
    }
    progress
}

/// Create only authored application files. Compiler/lowering output remains
/// virtual and is never part of this starter directory.
pub async fn handle_init(directory: PathBuf, target: String) -> Result<()> {
    let target = parse_target(&target)?;
    if directory.exists()
        && std::fs::read_dir(&directory)
            .with_context(|| format!("cannot inspect {}", directory.display()))?
            .next()
            .is_some()
    {
        bail!(
            "refusing to initialize non-empty directory {}; choose an empty directory",
            directory.display()
        );
    }
    std::fs::create_dir_all(directory.join("src"))?;
    std::fs::create_dir_all(directory.join("tests"))?;
    write_new(
        &directory.join("axiom.app.toml"),
        &format!(
            "[app]\nid = \"starter\"\ntarget = \"{}\"\n\n[source]\nentry = \"src/main.acore\"\n",
            target.as_str()
        ),
    )?;
    write_new(&directory.join("src/main.acore"), STARTER_SOURCE)?;
    write_new(&directory.join("tests/smoke.acore"), STARTER_TEST)?;
    write_new(&directory.join("README.md"), STARTER_README)?;
    println!(
        "Created authored Acore UI starter at {}. Next: axiom run src/main.acore --target {}",
        directory.display(),
        target.as_str()
    );
    Ok(())
}

const IOS_HOST_BUNDLE_ID: &str = "dev.axiomcore.uihost";
const ANDROID_HOST_BUNDLE_ID: &str = "dev.axiomcore.uihost";
const ANDROID_HOST_ACTIVITY_COMPONENT: &str =
    "dev.axiomcore.uihost/com.axiom.uihost.AxiomHostActivity";
const HOST_ARTIFACT_MARKER: &str = "axiom.host.artifact.sha256";
const NATIVE_RUNTIME_CONFIG_MARKER: &str = "axiom.runtime.config.sha256";
// Failed/rejected acknowledgements name the attempted graph, not the last
// successfully applied one. Keep that successful base for compatible retries.
const NATIVE_APPLIED_GRAPH_MARKER: &str = "axiom.applied.graph.revision";
// Host protocol v3 retains the v2 delivery acknowledgement and adds a bounded,
// graph-bound Lynx diagnostic channel. Older hosts can render bundles but
// cannot provide the error visibility required by `axiom run`.
// 0.6.6 is the first native host release built against the language-neutral
// extension provenance schema. Older native runtimes reject those canonical
// package bytes before any contract operation can start, which otherwise
// surfaces as a misleading query failure in applications using extensions.
const IOS_HOST_PROTOCOL_MINIMUM: &str = "0.6.6";
// Android delivery uses an Axiom-owned development APK. It is separate from a
// future end-user application build because adb app-private transport requires
// a debuggable host.
// Android embeds the same native package decoder and shares this compatibility
// boundary with iOS.
const ANDROID_HOST_PROTOCOL_MINIMUM: &str = "0.6.6";
// Web uses the separately versioned browser extension kernel; 0.6.5 already
// implements the current package boundary and renderer surface.
const WEB_HOST_PROTOCOL_MINIMUM: &str = "0.6.5";

fn ui_debug_enabled() -> bool {
    ["AXIOM_UI_DEBUG", "DEBUG"].into_iter().any(|name| {
        std::env::var(name)
            .ok()
            .is_some_and(|value| ui_debug_value(&value))
    })
}

fn ui_debug_value(value: &str) -> bool {
    matches!(
        value.trim().to_ascii_lowercase().as_str(),
        "1" | "true" | "yes" | "on"
    )
}

/// Run the compiler core without materializing generated files or invoking a
/// native host. The continuous session command below owns watching/revisions.
pub async fn handle_check(source: PathBuf, lock: PathBuf, target: String) -> Result<()> {
    let target = parse_target(&target)?;
    let result = compile_path(&source, lock.clone(), target)?;
    let virtual_build = result
        .virtual_build
        .expect("valid compilation lowers virtually");
    println!(
        "Checked UI module {} ({} virtual read-only file(s), graph {}).",
        result.ir.expect("valid compilation has IR").module,
        virtual_build.files.len(),
        virtual_build.graph_revision
    );
    Ok(())
}

/// Own a long-lived file-watch session. Authored Acore remains the only source
/// in the workspace; the adapter uses a permission-private cache because the
/// pinned ReactLynx compiler requires filesystem inputs.
pub async fn handle_run(
    source: PathBuf,
    lock: PathBuf,
    target: String,
    once: bool,
    launch: bool,
) -> Result<()> {
    handle_run_internal(source, lock, target, once, launch, None).await
}

pub async fn handle_run_with_packages(
    source: PathBuf,
    lock: PathBuf,
    package_lock: PathBuf,
    target: String,
    once: bool,
    launch: bool,
) -> Result<()> {
    handle_run_internal(source, lock, target, once, launch, Some(package_lock)).await
}

async fn handle_run_internal(
    source: PathBuf,
    lock: PathBuf,
    target: String,
    once: bool,
    launch: bool,
    package_lock: Option<PathBuf>,
) -> Result<()> {
    let target = parse_target(&target)?;
    let package_lock = package_lock.or_else(|| default_component_package_lock(&source));
    if target == UiTarget::Web && !once {
        return handle_run_web(source, lock, package_lock, launch).await;
    }
    // `--once` is the non-interactive compiler/CI form. A normal development
    // session owns the friendly UI Host installation prompt.
    let host = if once || !launch {
        None
    } else {
        Some(ensure_ui_host(target).await?)
    };
    // `Path::parent("main.acore")` is an empty path rather than `None`.
    // Passing that empty path to notify causes its opaque "No path was found"
    // error after an otherwise useful compiler diagnostic. Normalize relative
    // single-file invocations to the current directory before constructing the
    // recursive authored-input watch root.
    let asset_root = source
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."))
        .to_path_buf();
    let options = UiCompileOptions {
        target,
        lock_path: lock.clone(),
        asset_root: Some(asset_root.clone()),
    };
    let package_lock_watch = package_lock.clone();
    let mut session = match package_lock {
        Some(package_lock) => UiDevelopmentSession::new_for_source_with_package_lock(
            options,
            source.clone(),
            package_lock,
        ),
        None => UiDevelopmentSession::new_for_source(options, source.clone()),
    };
    let initial = apply_path(&mut session, &source)?;
    report_reload(&initial);
    if session.last_good().is_none() {
        bail!("initial UI source did not compile; see the diagnostics above");
    }
    if let Some(host) = host.as_ref() {
        deliver_last_good(&session, host, &initial, &source, &lock, &asset_root)?;
    }
    if once {
        return Ok(());
    }

    let source = canonical_or_original(&source);
    let lock = canonical_or_original(&lock);
    // macOS FSEvents commonly emits more than one notification for a single
    // editor save. A graph revision is the authoritative debouncing key: do
    // not compile, report, or deliver an identical graph twice.
    let mut last_observed_graph_revision = initial.graph_revision.clone();
    let diagnostic_source = host.as_ref().map(native_diagnostic_source).transpose()?;
    let mut seen_native_diagnostics = HashSet::new();
    let mut diagnostic_tick = tokio::time::interval(Duration::from_secs(1));
    diagnostic_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let (event_tx, mut event_rx) = mpsc::unbounded_channel();
    let mut watcher = RecommendedWatcher::new(
        move |event| {
            let _ = event_tx.send(event);
        },
        notify::Config::default(),
    )?;
    // Acore and declared assets are the only authored UI inputs. Recursive
    // watching keeps nested `images/` folders responsive without watching the
    // opaque compiler cache or generated toolchain files.
    watch_ui_source_root(&mut watcher, &asset_root)?;
    let mut package_paths =
        watch_component_package_inputs(&mut watcher, package_lock_watch.as_deref(), &asset_root)?;
    if !same_path(nonempty_parent(&lock), &asset_root) {
        watch_parent(&mut watcher, &lock)?;
    }
    let dependency_paths = if crate::commands::run::is_managed_development_lock(&lock) {
        crate::commands::run::frontend_dependency_paths(&source)?
    } else {
        Vec::new()
    };
    watch_frontend_dependency_paths(&mut watcher, &dependency_paths, &asset_root)?;

    if ui_debug_enabled() {
        println!(
            "Watching {} for {} UI updates. Native delivery uses an opaque Axiom cache; no generated UI source is written to this workspace. Press Ctrl-C to stop.",
            source.display(), target.as_str()
        );
    } else {
        println!(
            "Watching {} for {} changes. Press Ctrl-C to stop.",
            source.display(),
            target.as_str()
        );
    }
    loop {
        tokio::select! {
            _ = tokio::signal::ctrl_c() => return Ok(()),
            _ = diagnostic_tick.tick(), if diagnostic_source.is_some() => {
                for diagnostic in read_native_diagnostics(
                    diagnostic_source.as_ref().expect("guarded diagnostic source"),
                ) {
                    let identity = format!(
                        "{}:{}:{}",
                        diagnostic.sequence, diagnostic.graph_revision, diagnostic.id
                    );
                    if seen_native_diagnostics.insert(identity) {
                        report_native_diagnostic(&diagnostic);
                    }
                }
            }
            event = event_rx.recv() => match event {
                Some(Ok(event)) if event.paths.iter().any(|path| same_path(path, &source) || same_path(path, &lock) || frontend_dependency_changed(path, &dependency_paths) || frontend_dependency_changed(path,&package_paths) || declared_ui_input_path(&session, &asset_root, path)) => {
                    let dependency_changed = event.paths.iter().any(|path| frontend_dependency_changed(path, &dependency_paths));
                    let package_changed=event.paths.iter().any(|path|frontend_dependency_changed(path,&package_paths));
                    if package_changed{if let Ok(next)=component_package_input_paths(package_lock_watch.as_deref()){package_paths=next;}}
                    if dependency_changed {
                        if let Err(error) = crate::commands::run::prepare_frontend(&source, None, false).await {
                            eprintln!("Could not prepare the changed frontend dependency: {error}");
                            continue;
                        }
                    }
                    match apply_path(&mut session, &source) {
                        Ok(update) => {
                            let graph_changed = observe_graph_revision(
                                &mut last_observed_graph_revision,
                                &update.graph_revision,
                            );
                            if !graph_changed && !dependency_changed {
                                if package_changed&&matches!(update.outcome,HotReloadOutcome::RejectedLastGood{..}){report_reload(&update);}
                                continue;
                            }
                            if graph_changed {
                                report_reload(&update);
                            }
                            if let Some(host) = host.as_ref() {
                                if let Err(error) = deliver_last_good(&session, host, &update, &source, &lock, &asset_root) {
                                    if ui_debug_enabled() {
                                        eprintln!("AXIOM_UI_DELIVERY: {error:#}");
                                    } else {
                                        eprintln!("UI update failed: {error}");
                                    }
                                }
                            }
                        }
                        Err(error) if ui_debug_enabled() => {
                            eprintln!("AXIOM_UI_WATCH_READ: {error:#}")
                        }
                        Err(error) => eprintln!("Could not apply the UI edit: {error}"),
                    }
                }
                Some(Err(error)) if ui_debug_enabled() => {
                    eprintln!("AXIOM_UI_WATCH: {error:#}")
                }
                Some(Err(error)) => eprintln!("UI file watcher error: {error}"),
                Some(Ok(_)) => {},
                None => bail!("Acore UI file watcher stopped unexpectedly"),
            }
        }
    }
}

#[derive(Clone)]
struct WebHostState {
    app: Arc<RwLock<Vec<u8>>>,
    files: Arc<HashMap<String, Vec<u8>>>,
    extension_files: Arc<RwLock<BTreeMap<String, Vec<u8>>>>,
    asset_root: PathBuf,
    declared_assets: Arc<RwLock<BTreeMap<String, axiom_ui::UiAsset>>>,
    reload: broadcast::Sender<String>,
    diagnostics: mpsc::UnboundedSender<WebDiagnostic>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
struct WebDiagnostic {
    severity: String,
    code: String,
    message: String,
    #[serde(default)]
    graph_revision: String,
}

async fn web_index(State(state): State<WebHostState>) -> impl IntoResponse {
    web_static_response(&state, "index.html")
}

async fn web_static(
    State(state): State<WebHostState>,
    AxumPath(path): AxumPath<String>,
) -> impl IntoResponse {
    web_static_response(&state, &path)
}

async fn web_extension(
    State(state): State<WebHostState>,
    AxumPath(path): AxumPath<String>,
) -> Response<Body> {
    if path.is_empty()
        || !Path::new(&path)
            .components()
            .all(|part| matches!(part, Component::Normal(_)))
    {
        return Response::builder()
            .status(StatusCode::NOT_FOUND)
            .body(Body::empty())
            .unwrap();
    }
    let full_path = format!("runtime/extensions/{path}");
    let bytes = state
        .extension_files
        .read()
        .expect("extension artifact lock poisoned")
        .get(&full_path)
        .cloned();
    let Some(bytes) = bytes else {
        return Response::builder()
            .status(StatusCode::NOT_FOUND)
            .body(Body::empty())
            .unwrap();
    };
    Response::builder()
        .header(
            header::CONTENT_TYPE,
            mime_guess::from_path(&full_path)
                .first_or_octet_stream()
                .as_ref(),
        )
        .header(header::CACHE_CONTROL, "no-store")
        .body(Body::from(bytes))
        .unwrap()
}

fn web_static_response(state: &WebHostState, path: &str) -> Response<Body> {
    let file = state
        .files
        .get(path)
        .map(|bytes| (path, bytes))
        .or_else(|| {
            (!path.contains('.'))
                .then(|| {
                    state
                        .files
                        .get("index.html")
                        .map(|bytes| ("index.html", bytes))
                })
                .flatten()
        });
    let Some((served_path, bytes)) = file else {
        return Response::builder()
            .status(StatusCode::NOT_FOUND)
            .body(Body::empty())
            .unwrap();
    };
    Response::builder()
        .header(
            header::CONTENT_TYPE,
            mime_guess::from_path(served_path)
                .first_or_octet_stream()
                .as_ref(),
        )
        .header(header::CACHE_CONTROL, "no-store")
        .body(Body::from(bytes.clone()))
        .unwrap()
}

async fn web_app(State(state): State<WebHostState>) -> Response<Body> {
    let bytes = state.app.read().expect("web app lock poisoned").clone();
    Response::builder()
        .header(header::CONTENT_TYPE, "application/json")
        .header(header::CACHE_CONTROL, "no-store")
        .body(Body::from(bytes))
        .unwrap()
}

async fn web_asset(
    State(state): State<WebHostState>,
    AxumPath(path): AxumPath<String>,
) -> Response<Body> {
    if path.is_empty()
        || !Path::new(&path)
            .components()
            .all(|part| matches!(part, Component::Normal(_)))
        || !state
            .declared_assets
            .read()
            .expect("asset lock poisoned")
            .contains_key(&path)
    {
        return Response::builder()
            .status(StatusCode::NOT_FOUND)
            .body(Body::empty())
            .unwrap();
    }
    let file = state.asset_root.join(&path);
    let asset = state
        .declared_assets
        .read()
        .expect("asset lock poisoned")
        .get(&path)
        .cloned();
    match asset
        .context("asset not declared")
        .and_then(|a| a.bytes(&state.asset_root))
    {
        Ok(bytes) => Response::builder()
            .header(
                header::CONTENT_TYPE,
                mime_guess::from_path(&file)
                    .first_or_octet_stream()
                    .as_ref(),
            )
            .header(header::CACHE_CONTROL, "no-store")
            .body(Body::from(bytes))
            .unwrap(),
        Err(_) => Response::builder()
            .status(StatusCode::NOT_FOUND)
            .body(Body::empty())
            .unwrap(),
    }
}

async fn web_events(
    State(state): State<WebHostState>,
) -> Sse<impl futures::Stream<Item = std::result::Result<SseEvent, std::convert::Infallible>>> {
    let receiver = state.reload.subscribe();
    let stream = futures::stream::unfold(receiver, |mut receiver| async move {
        loop {
            match receiver.recv().await {
                Ok(value) => {
                    return Some((
                        Ok(SseEvent::default().event("reload").data(value)),
                        receiver,
                    ))
                }
                Err(broadcast::error::RecvError::Lagged(_)) => continue,
                Err(broadcast::error::RecvError::Closed) => return None,
            }
        }
    });
    Sse::new(stream).keep_alive(axum::response::sse::KeepAlive::default())
}

async fn web_diagnostic(
    State(state): State<WebHostState>,
    Json(diagnostic): Json<WebDiagnostic>,
) -> StatusCode {
    if diagnostic.code == "WEB_RUNTIME"
        && matches!(
            diagnostic.message.as_str(),
            "ResizeObserver loop limit exceeded"
                | "ResizeObserver loop completed with undelivered notifications."
        )
    {
        return StatusCode::NO_CONTENT;
    }
    let _ = state.diagnostics.send(diagnostic);
    StatusCode::NO_CONTENT
}

fn extract_web_host(host: &UiHostInstallation) -> Result<HashMap<String, Vec<u8>>> {
    let artifact = host
        .artifact
        .as_ref()
        .ok_or_else(|| anyhow::anyhow!("web UI Host has no release artifact"))?;
    let archive_path = host.host_root.join(&artifact.file);
    let bytes = std::fs::read(&archive_path)
        .with_context(|| format!("cannot open web UI Host archive {}", archive_path.display()))?;
    if sha256_bytes(&bytes) != artifact.sha256 {
        bail!("AXIOM_UI_HOST_TAMPERED: installed web host artifact no longer matches its verified digest");
    }
    let mut archive = zip::ZipArchive::new(std::io::Cursor::new(bytes))
        .context("web UI Host archive is not a valid zip")?;
    let mut files = HashMap::new();
    for index in 0..archive.len() {
        let mut entry = archive.by_index(index)?;
        let name = entry.name().to_string();
        if !matches!(
            name.as_str(),
            "index.html"
                | "host.css"
                | "host.js"
                | "acore-schema.js"
                | "acore-pure.js"
                | "acore-dom.js"
                | "acore-observation.js"
                | "acore-reactive.js"
                | "acore-application.js"
                | "acore-auth.js"
                | "frontend-contract-delegation.js"
                | "acore-components.js"
                | "acore-contracts.js"
                | "acore-presentation.js"
                | "acore-environment.js"
                | "foreign-island.js"
                // Stage 7 (T2): selection, range, disclosure, scroll and paint foundations.
                | "acore-selection.js"
                | "acore-range.js"
                | "acore-disclosure.js"
                | "acore-scroll.js"
                | "acore-paint.js"
                | "acore-t2-dom.js"
                | "axiom-extension-browser-kernel.mjs"
                | "axiom-extension-worker.mjs"
                | "wasm-policy.mjs"
                | "axiom_runtime.js"
                | "axiom_runtime_bg.wasm"
        ) {
            continue;
        }
        let mut bytes = Vec::new();
        std::io::Read::read_to_end(&mut entry, &mut bytes)?;
        files.insert(name, bytes);
    }
    for required in web_host_required_files() {
        if !files.contains_key(*required) {
            bail!(
                "AXIOM_UI_HOST_WEB_INCOMPATIBLE: verified web UI Host archive is missing {required}; install a host release built with the current browser extension runtime"
            );
        }
    }
    Ok(files)
}

fn web_host_required_files() -> &'static [&'static str] {
    &[
        "index.html",
        "host.css",
        "host.js",
        "acore-schema.js",
        "acore-pure.js",
        "acore-dom.js",
        "acore-observation.js",
        "acore-reactive.js",
        "acore-components.js",
        "acore-contracts.js",
        "acore-presentation.js",
        "acore-environment.js",
        "acore-application.js",
        "frontend-contract-delegation.js",
        "foreign-island.js",
        "acore-selection.js",
        "acore-range.js",
        "acore-disclosure.js",
        "acore-scroll.js",
        "acore-paint.js",
        "acore-t2-dom.js",
        "axiom-extension-browser-kernel.mjs",
        "axiom-extension-worker.mjs",
        "wasm-policy.mjs",
        "axiom_runtime.js",
        "axiom_runtime_bg.wasm",
    ]
}

/// Confirm that a signed browser host archive actually carries the runtime
/// files claimed by its protocol version. Version metadata alone cannot prove
/// that an older release asset was built after a host-file addition.
fn web_host_archive_is_current(host: &UiHostInstallation) -> Result<bool> {
    if host.target != "web" {
        return Ok(true);
    }
    let artifact = match &host.artifact {
        Some(artifact) => artifact,
        None => return Ok(false),
    };
    let archive_path = host.host_root.join(&artifact.file);
    let bytes = match std::fs::read(&archive_path) {
        Ok(bytes) => bytes,
        Err(_) => return Ok(false),
    };
    if sha256_bytes(&bytes) != artifact.sha256 {
        return Ok(false);
    }
    let mut archive = match zip::ZipArchive::new(std::io::Cursor::new(bytes)) {
        Ok(archive) => archive,
        Err(_) => return Ok(false),
    };
    for required in web_host_required_files() {
        let Ok(entry) = archive.by_name(required) else {
            return Ok(false);
        };
        if entry.size() == 0 {
            return Ok(false);
        }
    }
    Ok(true)
}

#[allow(dead_code)] // no caller today; removing it is out of scope for a lint-only pass
fn web_model(compilation: &UiCompilation, lock_path: &Path, hot_reload: bool) -> Result<Vec<u8>> {
    web_model_with_runtime_config(
        compilation,
        hot_reload,
        build_verified_runtime_config_value(compilation, lock_path)?,
    )
}

fn web_model_with_runtime_config(
    compilation: &UiCompilation,
    hot_reload: bool,
    runtime_config: serde_json::Value,
) -> Result<Vec<u8>> {
    let ir = compilation
        .ir
        .as_ref()
        .ok_or_else(|| anyhow::anyhow!("valid web compilation has no UI IR"))?;
    let stylesheet = compilation
        .virtual_build
        .as_ref()
        .and_then(|build| build.files.get("virtual/axiom-ui.css"))
        // Portable lowering uses bundle-relative assets. The inline browser
        // stylesheet shares the declared, digest-checked asset endpoint used
        // by DOM values, in development and packaged applications alike.
        // An absolute path also preserves resolution on nested application URLs.
        .map(|file| {
            file.content
                .replace("url(\"./assets/", "url(\"/__axiom/assets/")
        })
        .unwrap_or_default();
    Ok(serde_json::to_vec(&serde_json::json!({
        "format": if hot_reload { "axiom-web-development/v1" } else { "axiom-web-application/v1" },
        "hotReload": hot_reload,
        "graphRevision": compilation.context.graph_revision,
        "ir": ir,
        "irSha256": axiom_ui::inspector::ir_fingerprint(ir)?,
        "stylesheet": stylesheet,
        "runtimeConfig": runtime_config,
    }))?)
}

fn web_declared_assets(compilation: &UiCompilation) -> BTreeMap<String, axiom_ui::UiAsset> {
    compilation
        .ir
        .as_ref()
        .into_iter()
        .flat_map(|ir| {
            ir.assets
                .iter()
                .map(|asset| (asset.path.clone(), asset.clone()))
        })
        .collect()
}

fn open_default_browser(url: &str) -> Result<()> {
    if std::env::var("AXIOM_UI_WEB_NO_OPEN")
        .ok()
        .is_some_and(|value| ui_debug_value(&value))
    {
        return Ok(());
    }
    let status = if cfg!(target_os = "macos") {
        Command::new("open").arg(url).status()
    } else if cfg!(target_os = "windows") {
        Command::new("cmd").args(["/C", "start", "", url]).status()
    } else {
        Command::new("xdg-open").arg(url).status()
    }
    .context("cannot launch the default browser")?;
    if !status.success() {
        bail!("default browser launcher exited with {status}");
    }
    Ok(())
}

pub(crate) fn open_application_browser(url: &str) -> Result<()> {
    open_default_browser(url)
}

async fn handle_run_web(
    source: PathBuf,
    lock: PathBuf,
    package_lock: Option<PathBuf>,
    launch: bool,
) -> Result<()> {
    let host = ensure_ui_host(UiTarget::Web).await?;
    let asset_root = source
        .parent()
        .filter(|path| !path.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."))
        .to_path_buf();
    let options = UiCompileOptions {
        target: UiTarget::Web,
        lock_path: lock.clone(),
        asset_root: Some(asset_root.clone()),
    };
    let package_lock_watch = package_lock.clone();
    let mut session = match package_lock {
        Some(package_lock) => UiDevelopmentSession::new_for_source_with_package_lock(
            options,
            source.clone(),
            package_lock,
        ),
        None => UiDevelopmentSession::new_for_source(options, source.clone()),
    };
    let initial = apply_path(&mut session, &source)?;
    report_reload(&initial);
    let compilation = session.last_good().ok_or_else(|| {
        anyhow::anyhow!("web UI was not launched because the initial source did not compile")
    })?;
    let initial_extensions = assemble_verified_extensions(&source, compilation, UiTarget::Web)?;
    let initial_runtime_config = development_runtime_config_value(
        &source,
        compilation,
        &lock,
        &initial_extensions,
        UiTarget::Web,
    )?;
    let development_host_files = development_web_host_files(&host, &initial_runtime_config)?;
    let (reload, _) = broadcast::channel(16);
    let (diagnostic_tx, mut diagnostic_rx) = mpsc::unbounded_channel();
    let state = WebHostState {
        app: Arc::new(RwLock::new(web_model_with_runtime_config(
            compilation,
            true,
            initial_runtime_config,
        )?)),
        files: Arc::new(development_host_files),
        extension_files: Arc::new(RwLock::new(initial_extensions.files)),
        asset_root: asset_root.clone(),
        declared_assets: Arc::new(RwLock::new(web_declared_assets(compilation))),
        reload,
        diagnostics: diagnostic_tx,
    };
    let router = Router::new()
        .route("/", get(web_index))
        .route("/__axiom/app.json", get(web_app))
        .route("/__axiom/events", get(web_events))
        .route("/__axiom/diagnostics", post(web_diagnostic))
        .route("/__axiom/assets/*path", get(web_asset))
        .route("/runtime/extensions/*path", get(web_extension))
        .route("/*path", get(web_static))
        .with_state(state.clone());
    let requested_port = std::env::var("AXIOM_UI_WEB_PORT")
        .ok()
        .and_then(|value| value.parse().ok())
        .unwrap_or(0);
    let listener = tokio::net::TcpListener::bind(("127.0.0.1", requested_port)).await?;
    let address = listener.local_addr()?;
    tokio::spawn(async move {
        if let Err(error) = axum::serve(listener, router).await {
            eprintln!("Web UI server stopped: {error}");
        }
    });
    let url = format!("http://{address}/");
    if launch {
        open_default_browser(&url)?;
        println!("Opened Axiom UI at {url}");
    } else {
        println!("Axiom UI is ready at {url} (pass --launch to open a browser)");
    }

    let source = canonical_or_original(&source);
    let lock = canonical_or_original(&lock);
    let extension_workflow = canonical_or_original(&asset_root.join("AxiomExtensions.toml"));
    let mut last_observed_graph_revision = initial.graph_revision;
    let (event_tx, mut event_rx) = mpsc::unbounded_channel();
    let mut watcher = RecommendedWatcher::new(
        move |event| {
            let _ = event_tx.send(event);
        },
        notify::Config::default(),
    )?;
    watch_ui_source_root(&mut watcher, &asset_root)?;
    let mut package_paths =
        watch_component_package_inputs(&mut watcher, package_lock_watch.as_deref(), &asset_root)?;
    if !same_path(nonempty_parent(&lock), &asset_root) {
        watch_parent(&mut watcher, &lock)?;
    }
    let dependency_paths = if crate::commands::run::is_managed_development_lock(&lock) {
        crate::commands::run::frontend_dependency_paths(&source)?
    } else {
        Vec::new()
    };
    watch_frontend_dependency_paths(&mut watcher, &dependency_paths, &asset_root)?;
    println!(
        "Watching {} for web changes. Press Ctrl-C to stop.",
        source.display()
    );
    loop {
        tokio::select! {
            _ = tokio::signal::ctrl_c() => return Ok(()),
            Some(diagnostic) = diagnostic_rx.recv() => {
                if ui_debug_enabled() { eprintln!("Web UI {} {} graph {}: {}", diagnostic.severity, diagnostic.code, diagnostic.graph_revision, diagnostic.message); }
                else { eprintln!("UI {} {}: {}", diagnostic.severity, diagnostic.code, diagnostic.message); }
            }
            event = event_rx.recv() => match event {
                Some(Ok(event)) if event.paths.iter().any(|path| same_path(path, &source) || same_path(path, &lock) || same_path(path, &extension_workflow) || frontend_dependency_changed(path, &dependency_paths) || frontend_dependency_changed(path,&package_paths) || declared_ui_input_path(&session, &asset_root, path)) => {
                    let dependency_changed = event.paths.iter().any(|path| frontend_dependency_changed(path, &dependency_paths));
                    let package_changed=event.paths.iter().any(|path|frontend_dependency_changed(path,&package_paths));
                    if package_changed{if let Ok(next)=component_package_input_paths(package_lock_watch.as_deref()){package_paths=next;}}
                    if dependency_changed {
                        if let Err(error) = crate::commands::run::prepare_frontend(&source, None, false).await {
                            eprintln!("Could not prepare the changed frontend dependency: {error}");
                            continue;
                        }
                    }
                    let extension_changed = dependency_changed || event.paths.iter().any(|path| same_path(path, &extension_workflow));
                    match apply_path(&mut session, &source) {
                        Ok(update) => {
                            let graph_changed = observe_graph_revision(&mut last_observed_graph_revision, &update.graph_revision);
                            if graph_changed || package_changed&&matches!(update.outcome,HotReloadOutcome::RejectedLastGood{..}) {
                                report_reload(&update);
                            }
                            if !matches!(update.outcome, HotReloadOutcome::RejectedLastGood { .. })
                                && (graph_changed || extension_changed) {
                                    if let Some(compilation) = session.last_good() {
                                    match assemble_verified_extensions(&source, compilation, UiTarget::Web)
                                        .and_then(|assembly| {
                                            let config = development_runtime_config_value(&source, compilation, &lock, &assembly, UiTarget::Web)?;
                                            let app = web_model_with_runtime_config(compilation, true, config)?;
                                            Ok((assembly, app))
                                        }) {
                                        Ok((assembly, app)) => {
                                            let previous_contracts = state.app.read().expect("web app lock poisoned");
                                            let prior_contract_set = serde_json::from_slice::<serde_json::Value>(&previous_contracts)
                                                .ok()
                                                .and_then(|model| model.pointer("/runtimeConfig/contracts").cloned());
                                            drop(previous_contracts);
                                            let next_contract_set = serde_json::from_slice::<serde_json::Value>(&app)
                                                .ok()
                                                .and_then(|model| model.pointer("/runtimeConfig/contracts").cloned());
                                            let contracts_unchanged = prior_contract_set.is_some()
                                                && prior_contract_set == next_contract_set;
                                            *state.app.write().expect("web app lock poisoned") = app;
                                            *state.extension_files.write().expect("extension artifact lock poisoned") = assembly.files;
                                            *state.declared_assets.write().expect("asset lock poisoned") = web_declared_assets(compilation);
                                            let preserve_state = !extension_changed
                                                && contracts_unchanged
                                                && matches!(update.outcome, HotReloadOutcome::AppliedStatePreserved);
                                            let _ = state.reload.send(serde_json::json!({"graphRevision": update.graph_revision, "preserveState": preserve_state}).to_string());
                                            println!("Updated browser.");
                                        }
                                        Err(error) => eprintln!("Verified extension update rejected; the prior last-good extension set remains active: {error}"),
                                    }
                                    }
                                }
                        }
                        Err(error) => eprintln!("Could not apply the UI edit: {error}"),
                    }
                }
                Some(Err(error)) => eprintln!("UI file watcher error: {error}"),
                Some(Ok(_)) => {}
                None => bail!("Acore UI file watcher stopped unexpectedly"),
            }
        }
    }
}

fn development_web_host_files(
    host: &UiHostInstallation,
    _runtime_config: &serde_json::Value,
) -> Result<HashMap<String, Vec<u8>>> {
    let mut files = extract_web_host(host)?;
    // Debug builds can evolve Inspector hooks with the local web shell.
    // Release builds use the verified archive and never embed or consult the
    // compiler machine's checkout as an implicit unsigned override.
    #[cfg(debug_assertions)]
    {
        let source_root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../axiom-ui-host/web");
        for name in [
            "index.html",
            "host.css",
            "host.js",
            "acore-schema.js",
            "acore-pure.js",
            "acore-dom.js",
            "acore-observation.js",
            "acore-reactive.js",
            "acore-components.js",
            "acore-contracts.js",
            "acore-presentation.js",
            "acore-environment.js",
            "acore-application.js",
            "acore-auth.js",
            "frontend-contract-delegation.js",
            "acore-selection.js",
            "acore-range.js",
            "acore-disclosure.js",
            "acore-scroll.js",
            "acore-paint.js",
            "acore-t2-dom.js",
        ] {
            let source = source_root.join(name);
            if source.is_file() {
                files.insert(
                    name.to_string(),
                    std::fs::read(&source)
                        .with_context(|| format!("could not read {}", source.display()))?,
                );
            }
        }
    }
    let host_js = files
        .get_mut("host.js")
        .context("verified Web UI Host archive is missing host.js")?;
    host_js.extend_from_slice(WEB_INSPECTOR_DEVELOPMENT_SOURCE.as_bytes());
    Ok(files)
}

fn native_diagnostic_source(host: &UiHostInstallation) -> Result<NativeDiagnosticSource> {
    match host.target.as_str() {
        "ios" => {
            let device = select_ios_simulator()?;
            let container = ios_host_data_container(&device)?.ok_or_else(|| {
                anyhow::anyhow!("Axiom UI Host Simulator diagnostics container is unavailable")
            })?;
            Ok(NativeDiagnosticSource::Ios(
                PathBuf::from(container.trim())
                    .join("Library/Application Support/AxiomUIHost/axiom.app.diagnostic.json"),
            ))
        }
        "android" => Ok(NativeDiagnosticSource::Android(select_android_emulator()?)),
        other => bail!("AXIOM_UI_TARGET_UNSUPPORTED: no native diagnostics adapter for {other}"),
    }
}

fn read_native_diagnostics(source: &NativeDiagnosticSource) -> Vec<NativeUiDiagnostic> {
    let text = match source {
        NativeDiagnosticSource::Ios(path) => std::fs::read_to_string(path).ok(),
        NativeDiagnosticSource::Android(device) => {
            android_private_text(device, "axiom.app.diagnostic.json")
        }
    };
    let Some(text) = text else { return Vec::new() };
    let Ok(envelope) = serde_json::from_str::<NativeUiDiagnosticEnvelope>(&text) else {
        return Vec::new();
    };
    if envelope.format != "axiom-ui-host-diagnostics/v1" {
        return Vec::new();
    }
    envelope.diagnostics
}

fn report_native_diagnostic(diagnostic: &NativeUiDiagnostic) {
    if ui_debug_enabled() {
        eprintln!(
            "Native UI {} {} at delivery #{} graph {}: {}{}",
            diagnostic.severity,
            diagnostic.code,
            diagnostic.sequence,
            diagnostic.graph_revision,
            diagnostic.message,
            if diagnostic.suggestion.is_empty() {
                String::new()
            } else {
                format!(" Suggestion: {}", diagnostic.suggestion)
            }
        );
    } else {
        eprintln!(
            "UI {} {}: {}",
            diagnostic.severity, diagnostic.code, diagnostic.message
        );
    }
}

pub async fn handle_host_install(
    target: String,
    release_manifest: Option<PathBuf>,
    variant: Option<String>,
    host_root: Option<PathBuf>,
    non_interactive: bool,
    version: Option<String>,
    offline: bool,
) -> Result<()> {
    let target = parse_target(&target)?;
    if offline && release_manifest.is_none() {
        let version = version.context("--offline requires --version or --release-manifest")?;
        let manifest = host_lifecycle::cached_manifest(target, &version, variant.as_deref())?;
        return install_released_ui_host(target, &manifest, variant, true);
    }
    if let Some(version) = version {
        if release_manifest.is_some() || host_root.is_some() {
            bail!("--version cannot be combined with --release-manifest or --host-root");
        }
        return install_selected_released_ui_host(target, variant, Some(version)).await;
    }
    install_ui_host(
        target,
        release_manifest,
        variant,
        host_root,
        non_interactive,
    )
    .await
}

pub async fn handle_host_rollback(
    target: String,
    version: Option<String>,
    variant: Option<String>,
) -> Result<()> {
    host_lifecycle::rollback(parse_target(&target)?, version, variant)
}

pub async fn handle_host_quarantine(
    target: String,
    version: String,
    incident: String,
) -> Result<()> {
    host_lifecycle::quarantine(parse_target(&target)?, version, incident)
}

pub async fn handle_host_status(target: String) -> Result<()> {
    let target = parse_target(&target)?;
    match read_ui_host(target)? {
        Some(host) => {
            println!(
                "UI Host for {} is set up at {}.",
                target.as_str(),
                host.host_root.display()
            );
            if let Some(artifact) = &host.artifact {
                println!(
                    "Installed release: {} ({})",
                    artifact.version, artifact.variant
                );
                if artifact.version == "0.0.0-validation" {
                    println!("Installed release is a legacy validation fixture. Run `axiom ui host install --target {}` to replace it with the latest verified release.", target.as_str());
                }
                if let Some(metadata) = &host.toolchain {
                    println!("Frontend toolchain: {}", metadata.frontend_toolchain_id);
                    println!(
                        "Renderer engine: {} ({})",
                        metadata.engine_version, metadata.engine_commit
                    );
                    println!("Compatibility: verified for this compiler's IR and helpers");
                }
                println!(
                    "Compatible retained releases: {}",
                    host_lifecycle::history(target)?.len()
                );
            } else {
                println!("Installed host: local development source");
            }
            if host.delivery_adapter_ready {
                println!("UI bundle delivery: ready (state-preserving patches are capability-negotiated; the host reports any state-reset fallback)");
            } else {
                println!(
                    "UI bundle delivery: unavailable — install Axiom UI Host {} or later",
                    host_protocol_minimum(target)
                );
            }
        }
        None => println!("UI Host for {} is not installed.", target.as_str()),
    }
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(30))
        .user_agent(format!("axiom-cli/{}", env!("CARGO_PKG_VERSION")))
        .build()?;
    match compatible_ui_host_release(&client,target,None).await {
        Ok(release) => println!("Available qualified compatible release: {}. Select with `axiom ui host install --target {} --version {}`.",
            release.tag_name,target.as_str(),release.tag_name.trim_start_matches(UI_HOST_RELEASE_TAG_PREFIX)),
        Err(error) => println!("Available qualified updates: unavailable ({error}). Compatible retained releases remain available with --offline --version."),
    }
    Ok(())
}

/// Recover only the host's disposable delivery control records. This never
/// deletes a verified archive, Acore source, the opaque compiler cache, or a
/// last-good bundle. It is the deterministic escape hatch for a stale host
/// acknowledgement after an interrupted development session.
pub async fn handle_host_recover(target: String) -> Result<()> {
    let target = parse_target(&target)?;
    let host = read_ui_host(target)?.ok_or_else(|| {
        anyhow::anyhow!("AXIOM_UI_HOST_MISSING: install the UI Host before running recovery")
    })?;
    if !host_supports_delivery(&host) {
        bail!("AXIOM_UI_HOST_UPGRADE_REQUIRED: install a current Axiom UI Host before recovery");
    }
    match target {
        UiTarget::Ios => recover_ios_host()?,
        UiTarget::Android => recover_android_host()?,
        UiTarget::Web => println!("Recovered the web UI Host. Restart `axiom run --target web` to create a fresh local browser session."),
    }
    Ok(())
}

fn recover_ios_host() -> Result<()> {
    let device = select_ios_simulator()?;
    let container = ios_host_data_container(&device)?.ok_or_else(|| anyhow::anyhow!(
        "AXIOM_UI_RECOVER_HOST_NOT_INSTALLED: install or run the Axiom UI Host on the selected Simulator first"
    ))?;
    let support = PathBuf::from(container.trim()).join("Library/Application Support/AxiomUIHost");
    for file in ["axiom.app.revision.json", "axiom.app.ack.json"] {
        let path = support.join(file);
        if path.exists() {
            std::fs::remove_file(&path).with_context(|| {
                format!("cannot clear stale host control record {}", path.display())
            })?;
        }
    }
    let _ = Command::new("xcrun")
        .args(["simctl", "terminate", &device, IOS_HOST_BUNDLE_ID])
        .output()?;
    require_success(
        "Axiom UI Host recovery launch",
        &Command::new("xcrun")
            .args(["simctl", "launch", &device, IOS_HOST_BUNDLE_ID])
            .output()?,
    )?;
    println!(
        "Recovered the iOS UI Host: restarted the app and cleared only stale delivery control records. The next `axiom run` will publish the current last-good bundle."
    );
    Ok(())
}

pub async fn handle_inspect(
    view: UiInspectView,
    source: PathBuf,
    lock: PathBuf,
    target: String,
    max_symbols: usize,
    package_lock: Option<PathBuf>,
) -> Result<()> {
    let result = if let Some(package_lock) = package_lock {
        let text = read_ui_source(&source)?;
        let result = axiom_ui::compile_ui_source_with_package_lock_at_path(
            &text,
            &source,
            &UiCompileOptions {
                target: parse_target(&target)?,
                lock_path: lock,
                asset_root: source.parent().map(Path::to_path_buf),
            },
            &package_lock,
        );
        print_diagnostics(&source, &result.diagnostics);
        if !result.is_valid() {
            bail!("Acore package-backed UI inspection failed");
        }
        result
    } else {
        compile_path(&source, lock, parse_target(&target)?)?
    };
    match view {
        UiInspectView::Ir => print_json(&result.ir),
        UiInspectView::Lowered => print_json(&result.virtual_build),
        UiInspectView::Facade => {
            let build = result
                .virtual_build
                .expect("valid compilation lowers virtually");
            let facade = build
                .files
                .get("virtual/axiom-facade.ts")
                .expect("lowerer always emits facade");
            print_json(facade)
        }
        UiInspectView::Context => {
            print_json(&compact_semantic_context(&result.context, max_symbols))
        }
        UiInspectView::Extensions => print_json(&extension_binding_inspection(&result)),
    }
    Ok(())
}

/// A compact, source-first inspection view for executable extension bindings.
/// It deliberately contains only authored spans, static import metadata, and
/// compiler-derived action identities. Runtime evidence is collected by
/// `axiom extensions run --audit-out` after package verification.
fn extension_binding_inspection(result: &UiCompilation) -> serde_json::Value {
    let Some(ir) = result.ir.as_ref() else {
        return serde_json::json!({
            "format": "axiom-ui-extension-bindings/v1",
            "status": "invalid-source",
        });
    };
    let mut invocations = Vec::new();
    for page in &ir.pages {
        for action in &page.actions {
            for step in axiom_ui::reactive_syntax::leaves(&action.steps) {
                let UiActionStep::ExtensionInvoke {
                    local_name,
                    alias,
                    export,
                    interface_sha256,
                    abi_symbol,
                    state_scope,
                    input,
                    span,
                } = step
                else {
                    continue;
                };
                invocations.push(serde_json::json!({
                    "page": page.name,
                    "pageSemanticId": page.semantic_id,
                    "action": action.name,
                    "actionSemanticId": action.semantic_id,
                    "localName": local_name,
                    "alias": alias,
                    "export": export,
                    "interfaceSha256": interface_sha256,
                    "abiSymbol": abi_symbol,
                    "stateScope": state_scope,
                    "inputExpression": input,
                    "sourceSpan": span,
                }));
            }
        }
    }
    serde_json::json!({
        "format": "axiom-ui-extension-bindings/v1",
        "status": "compiled",
        "module": ir.module,
        "target": ir.target,
        "graphRevision": result.virtual_build.as_ref().map(|build| &build.graph_revision),
        "imports": ir.extension_imports,
        "invocations": invocations,
    })
}

pub async fn handle_context(
    source: PathBuf,
    lock: PathBuf,
    target: String,
    max_symbols: usize,
) -> Result<()> {
    let result = compile_path(&source, lock, parse_target(&target)?)?;
    print_json(&compact_semantic_context(&result.context, max_symbols));
    Ok(())
}

pub async fn handle_ai_check(
    source: PathBuf,
    proposed: PathBuf,
    base: String,
    lock: PathBuf,
    target: String,
) -> Result<()> {
    let target = parse_target(&target)?;
    let source_text = std::fs::read_to_string(&source)?;
    let proposed_text = std::fs::read_to_string(&proposed)?;
    let mut session = UiDevelopmentSession::new_for_source(
        UiCompileOptions {
            target,
            lock_path: lock,
            asset_root: source.parent().map(Path::to_path_buf),
        },
        source.clone(),
    );
    let initial = session.apply_source(&source_text);
    if !matches!(initial.outcome, HotReloadOutcome::InitialLoad) {
        bail!("AI validation requires a valid base UI source");
    }
    let validation = session.validate_safe_edit(&base, &proposed_text);
    print_json(&validation);
    match validation.status {
        SafeEditStatus::Accepted => Ok(()),
        SafeEditStatus::RejectedInvalid => bail!("AI proposal failed compiler postconditions"),
        SafeEditStatus::StaleRevision => bail!("AI proposal was based on a stale graph revision"),
    }
}

pub async fn handle_doctor(target: String, json: bool) -> Result<()> {
    let target = parse_target(&target)?;
    let host = read_ui_host(target)?;
    let host_installed = host.is_some();
    let runtime_info = host.as_ref().and_then(read_installed_ios_runtime_info);
    let (native_host, ready_for_native_run, remediation) = match host {
        None => (
            "missing",
            false,
            "Run `axiom ui host install --target <target>` to set up the UI Host.",
        ),
        Some(host) if !host_supports_delivery(&host) => (
            "installed-outdated",
            false,
            "UI Host is verified but predates the current delivery and rendering contract. Install the latest Axiom UI Host.",
        ),
        Some(_) if target == UiTarget::Web && host.as_ref().is_some_and(host_supports_delivery) => (
            "ready", true,
            "The verified browser host and embedded Axiom Runtime WASM are ready.",
        ),
        Some(_) if target == UiTarget::Android && host.as_ref().is_some_and(host_supports_delivery) => (
            "delivery-ready", false,
            "Android native bundle delivery is ready, but contract-runtime event-channel conformance is still pending.",
        ),
        Some(_) if runtime_info.as_ref().is_some_and(|info| info.abi == 1 && info.module == 1 && info.facade == 1) => ("ready", true, "UI Host is installed and its ABI-v1 contract bridge is ready."),
        Some(_) => ("installed", false, "UI Host is installed but lacks the ABI-v1 verified contract bridge. Install the latest Axiom UI Host."),
    };
    let report = UiDoctorReport {
        format: "axiom-ui-doctor/v1",
        target: target.as_str().to_string(),
        compiler: "ready",
        virtual_graph: "ready",
        native_host,
        ready_for_native_run,
        diagnostic_code: if ready_for_native_run {
            "AXIOM_UI_HOST_READY"
        } else if host_installed {
            "AXIOM_UI_HOST_UPGRADE_REQUIRED"
        } else {
            "AXIOM_UI_HOST_MISSING"
        },
        remediation,
        runtime_abi_version: runtime_info.as_ref().map(|info| info.abi),
        runtime_module_version: runtime_info.as_ref().map(|info| info.module),
        runtime_facade_protocol_version: runtime_info.as_ref().map(|info| info.facade),
    };
    if json {
        print_json(&report);
    } else {
        println!("Acore UI compiler: ready");
        println!("Virtual graph: ready (workspace source generation disabled)");
        if let Some(runtime_info) = runtime_info {
            println!(
                "Native runtime: ABI {}, module {}, facade protocol {}",
                runtime_info.abi, runtime_info.module, runtime_info.facade
            );
        }
        println!(
            "{}: {} — {}",
            target.as_str(),
            report.diagnostic_code,
            report.remediation
        );
    }
    Ok(())
}

pub async fn handle_capabilities(
    target: String,
    kind: Option<UiCapabilityKind>,
    query: Option<String>,
    json: bool,
) -> Result<()> {
    let target = parse_target(&target)?;
    let registry = phase2_capability_registry();
    let kind = kind.map(CapabilityKind::from);
    let query = query.map(|value| value.to_lowercase());
    let selected = registry
        .capabilities
        .iter()
        .filter(|capability| kind.is_none_or(|expected| capability.kind == expected))
        .filter(|capability| {
            query.as_ref().is_none_or(|needle| {
                capability.id.to_lowercase().contains(needle)
                    || capability.name.to_lowercase().contains(needle)
                    || capability.acore_name.to_lowercase().contains(needle)
            })
        })
        .collect::<Vec<_>>();

    let mut status_counts = BTreeMap::<&str, usize>::new();
    for capability in &registry.capabilities {
        let status = capability
            .acore_support(target)
            .map(|support| support.status)
            .unwrap_or(AcoreSupportStatus::Unsupported);
        *status_counts.entry(status.as_str()).or_default() += 1;
    }

    if json {
        let capabilities = selected
            .iter()
            .map(|capability| {
                let acore = capability
                    .acore_support(target)
                    .expect("registry validation requires every Acore target");
                let upstream = capability
                    .upstream_support(target)
                    .expect("registry validation requires every upstream target");
                serde_json::json!({
                    "id": capability.id,
                    "kind": capability.kind,
                    "name": capability.name,
                    "acoreName": capability.acore_name,
                    "batch": capability.batch,
                    "stability": capability.stability,
                    "acoreStatus": acore.status,
                    "upstreamStatus": upstream.status,
                    "upstreamSince": upstream.since,
                    "source": capability.source,
                })
            })
            .collect::<Vec<_>>();
        print_json(&serde_json::json!({
            "format": registry.format,
            "registryVersion": registry.registry_version,
            "registrySha256": PHASE2_CAPABILITY_REGISTRY_SHA256,
            "renderer": registry.renderer,
            "documentation": registry.documentation,
            "target": target.as_str(),
            "counts": registry.counts,
            "targetStatusCounts": status_counts,
            "capabilities": capabilities,
        }));
        return Ok(());
    }

    println!(
        "Acore frontend registry {} · {} entries · sha256:{}",
        registry.registry_version,
        registry.capabilities.len(),
        &PHASE2_CAPABILITY_REGISTRY_SHA256[..12]
    );
    println!("Pinned Lynx renderer: {}", registry.renderer.commit);
    println!(
        "{}: {}",
        target.as_str(),
        status_counts
            .iter()
            .map(|(status, count)| format!("{count} {status}"))
            .collect::<Vec<_>>()
            .join(" · ")
    );
    if kind.is_some() || query.is_some() {
        if selected.is_empty() {
            bail!("no capabilities match the requested filter");
        }
        for capability in selected {
            let acore = capability
                .acore_support(target)
                .expect("registry validation requires every Acore target");
            let upstream = capability
                .upstream_support(target)
                .expect("registry validation requires every upstream target");
            let since = upstream
                .since
                .as_deref()
                .map(|value| format!(" since {value}"))
                .unwrap_or_default();
            println!(
                "{} · {} · Acore {} · upstream {:?}{} · {}",
                capability.id,
                capability.batch,
                acore.status.as_str(),
                upstream.status,
                since,
                capability.source.url
            );
        }
    } else {
        println!(
            "Filter entries with `axiom ui capabilities --target {} --kind <kind>` or `--query <name>`. Use `--json` for tooling.",
            target.as_str()
        );
    }
    Ok(())
}

#[derive(Debug, Clone, Copy)]
struct InstalledIosRuntimeInfo {
    abi: u32,
    module: u32,
    facade: u32,
}

fn read_installed_ios_runtime_info(host: &UiHostInstallation) -> Option<InstalledIosRuntimeInfo> {
    let artifact = host.artifact.as_ref()?;
    if artifact.variant != "simulator" {
        return None;
    }
    let app = extract_ios_host_application(&host.host_root.join(&artifact.file), &artifact.version)
        .ok()?;
    let output = Command::new("plutil")
        .args([
            "-convert",
            "json",
            "-o",
            "-",
            app.join("Info.plist").to_string_lossy().as_ref(),
        ])
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let plist: serde_json::Value = serde_json::from_slice(&output.stdout).ok()?;
    Some(InstalledIosRuntimeInfo {
        abi: plist["AxiomRuntimeABIVersion"].as_u64()? as u32,
        module: plist["AxiomRuntimeModuleVersion"].as_u64()? as u32,
        facade: plist["AxiomRuntimeFacadeProtocolVersion"].as_u64()? as u32,
    })
}

#[derive(Debug, Clone, Copy, ValueEnum)]
pub enum UiTestLayer {
    Reference,
    Adapter,
}

pub async fn handle_test_options(
    source: PathBuf,
    lock: PathBuf,
    target: String,
    suite: Option<PathBuf>,
    layer: Option<UiTestLayer>,
    report: Option<PathBuf>,
) -> Result<()> {
    if let Some(path) = suite {
        let layer = match layer.unwrap_or(UiTestLayer::Reference) {
            UiTestLayer::Reference => "reference",
            UiTestLayer::Adapter => "adapter",
        };
        let setup_failure = |message: &str, diagnostics: serde_json::Value| -> Result<()> {
            if let Some(path) = &report {
                write_ui_test_report(
                    path,
                    &serde_json::json!({
                        "format":"acore-application-test-report/v1","suiteKind":"application","target":target,"layer":layer,
                        "passed":false,"assertions":0,"skipped":[],"unsupported":[],"cases":[],
                        "setupFailure":message,"diagnostics":diagnostics
                    }),
                )?;
            }
            Ok(())
        };
        let parsed_target = match parse_target(&target) {
            Ok(target) => target,
            Err(error) => {
                setup_failure(&format!("{error:#}"), serde_json::json!([]))?;
                return Err(error);
            }
        };
        let suite_text = match std::fs::read_to_string(&path)
            .with_context(|| format!("read application suite {}", path.display()))
        {
            Ok(text) => text,
            Err(error) => {
                setup_failure(&format!("{error:#}"), serde_json::json!([]))?;
                return Err(error);
            }
        };
        if let Err(message) = axiom_ui::application_test::Suite::parse(&suite_text) {
            setup_failure(&message, serde_json::json!([]))?;
            bail!("application suite rejected: {message}");
        }
        let compilation = match compile_path_unchecked(&source, lock, parsed_target) {
            Ok(compilation) => compilation,
            Err(error) => {
                setup_failure(&format!("{error:#}"), serde_json::json!([]))?;
                return Err(error);
            }
        };
        if !compilation.is_valid() {
            print_diagnostics(&source, &compilation.diagnostics);
            setup_failure(
                "application suite setup rejected by the frontend compiler",
                serde_json::to_value(&compilation.diagnostics)?,
            )?;
            bail!("application suite setup rejected by the frontend compiler");
        }
        print_diagnostics(&source, &compilation.diagnostics);
        let execution = (|| -> Result<serde_json::Value> {
            let directory = tempfile::Builder::new()
                .prefix("axiom-ui-test-")
                .tempdir()?;
            std::fs::create_dir(directory.path().join("testing"))?;
            std::fs::create_dir(directory.path().join("web"))?;
            for (name, bytes) in [
                ("testing/run-suite.mjs", axiom_ui::application_test::RUNNER),
                ("testing/acore-testing.mjs", axiom_ui::application_test::API),
                (
                    "testing/reference-adapter.mjs",
                    axiom_ui::application_test::REFERENCE,
                ),
                (
                    "testing/web-bindings.mjs",
                    axiom_ui::application_test::WEB_BINDINGS,
                ),
                (
                    "web/host.js",
                    include_str!("../../../../axiom-ui-host/web/host.js"),
                ),
                ("testing/facade.mjs", axiom_ui::application_test::FACADE),
                (
                    "web/acore-schema.js",
                    include_str!("../../../../axiom-ui-host/web/acore-schema.js"),
                ),
                (
                    "web/acore-pure.js",
                    include_str!("../../../../axiom-ui-host/web/acore-pure.js"),
                ),
                (
                    "web/acore-observation.js",
                    include_str!("../../../../axiom-ui-host/web/acore-observation.js"),
                ),
                (
                    "web/acore-reactive.js",
                    include_str!("../../../../axiom-ui-host/web/acore-reactive.js"),
                ),
                (
                    "web/acore-contracts.js",
                    include_str!("../../../../axiom-ui-host/web/acore-contracts.js"),
                ),
                (
                    "web/acore-presentation.js",
                    include_str!("../../../../axiom-ui-host/web/acore-presentation.js"),
                ),
                (
                    "web/acore-environment.js",
                    include_str!("../../../../axiom-ui-host/web/acore-environment.js"),
                ),
                (
                    "web/acore-components.js",
                    include_str!("../../../../axiom-ui-host/web/acore-components.js"),
                ),
                (
                    "web/acore-selection.js",
                    include_str!("../../../../axiom-ui-host/web/acore-selection.js"),
                ),
                (
                    "web/acore-range.js",
                    include_str!("../../../../axiom-ui-host/web/acore-range.js"),
                ),
                (
                    "web/acore-disclosure.js",
                    include_str!("../../../../axiom-ui-host/web/acore-disclosure.js"),
                ),
                (
                    "web/acore-scroll.js",
                    include_str!("../../../../axiom-ui-host/web/acore-scroll.js"),
                ),
                (
                    "web/acore-paint.js",
                    include_str!("../../../../axiom-ui-host/web/acore-paint.js"),
                ),
                (
                    "web/acore-t2-dom.js",
                    include_str!("../../../../axiom-ui-host/web/acore-t2-dom.js"),
                ),
                (
                    "web/acore-application.js",
                    include_str!("../../../../axiom-ui-host/web/acore-application.js"),
                ),
                (
                    "web/acore-auth.js",
                    include_str!("../../../../axiom-ui-host/web/acore-auth.js"),
                ),
                (
                    "web/frontend-contract-delegation.js",
                    include_str!("../../../../axiom-ui-host/web/frontend-contract-delegation.js"),
                ),
            ] {
                std::fs::write(directory.path().join(name), bytes)?;
            }
            std::fs::write(
                directory.path().join("package.json"),
                "{\"type\":\"module\"}",
            )?;
            let input = serde_json::json!({"suite":serde_json::from_str::<serde_json::Value>(&suite_text)?,"target":target,"layer":layer,"compilation":{"ir":compilation.ir,"build":compilation.virtual_build,"target":target}});
            let mut child = Command::new("node")
                .arg(directory.path().join("testing/run-suite.mjs"))
                .stdin(std::process::Stdio::piped())
                .stdout(std::process::Stdio::piped())
                .stderr(std::process::Stdio::piped())
                .spawn()
                .context("application suites require Node.js 24 or newer")?;
            child
                .stdin
                .take()
                .unwrap()
                .write_all(&serde_json::to_vec(&input)?)?;
            let output = child.wait_with_output()?;
            let value: serde_json::Value =
                serde_json::from_slice(&output.stdout).with_context(|| {
                    format!(
                        "application test runner failed: {}",
                        String::from_utf8_lossy(&output.stderr)
                    )
                })?;
            if !output.status.success() && value["passed"] == true {
                bail!("application test runner exited unsuccessfully despite claiming success");
            }
            Ok(value)
        })();
        let mut value = match execution {
            Ok(value) => value,
            Err(error) => {
                setup_failure(&format!("{error:#}"), serde_json::json!([]))?;
                return Err(error);
            }
        };
        value["graphRevision"] = serde_json::json!(compilation.context.graph_revision);
        value["profile"] = serde_json::json!(axiom_ui::frontend_program::PROFILE_FORMAT);
        value["executionEvidence"] =
            serde_json::to_value(axiom_ui::application_test::execution_evidence(
                &value,
                compilation
                    .ir
                    .as_ref()
                    .context("compiled application IR missing")?,
                suite_text.as_bytes(),
                layer,
            )?)?;
        if let Some(path) = report {
            write_ui_test_report(&path, &value)?;
        }
        println!(
            "Application suite {}: target {}, layer {}, {} assertions, {} skipped, {} unsupported.",
            if value["passed"] == true {
                "passed"
            } else {
                "failed"
            },
            target,
            layer,
            value["assertions"],
            value["skipped"].as_array().map_or(0, Vec::len),
            value["unsupported"].as_array().map_or(0, Vec::len)
        );
        if value["passed"] != true {
            eprintln!("{}", serde_json::to_string_pretty(&value)?);
            bail!("application assertions failed; inspect the case/step, visible tree, requests and owner traces");
        }
        return Ok(());
    }
    handle_test(source, lock, target.clone()).await?;
    if let Some(path) = report {
        write_ui_test_report(
            &path,
            &serde_json::json!({
                "format":"acore-application-test-report/v1", "suiteKind":"compiler-session-smoke", "target":target,
                "layer":"compiler", "passed":true, "assertions":3, "skipped":[], "unsupported":[],
                "checks":["initial-load","compatible-update","invalid-edit-retains-last-good"], "interactionAssertions":0
            }),
        )?;
    }
    Ok(())
}

fn write_ui_test_report(path: &Path, value: &serde_json::Value) -> Result<()> {
    if let Some(parent) = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
    {
        std::fs::create_dir_all(parent)?;
    }
    let mut bytes = serde_json::to_vec_pretty(value)?;
    bytes.push(b'\n');
    std::fs::write(path, bytes)?;
    Ok(())
}

pub async fn handle_test(source: PathBuf, lock: PathBuf, target: String) -> Result<()> {
    let target = parse_target(&target)?;
    let source_text = std::fs::read_to_string(&source)?;
    let mut session = UiDevelopmentSession::new_for_source(
        UiCompileOptions {
            target,
            lock_path: lock,
            asset_root: source.parent().map(Path::to_path_buf),
        },
        source.clone(),
    );
    let first = session.apply_source(&source_text);
    if !matches!(first.outcome, HotReloadOutcome::InitialLoad) {
        print_diagnostics(&source, &first.diagnostics);
        bail!("UI test setup failed");
    }
    let compatible = session.apply_source(&format!("{}\n", source_text));
    let invalid = session.apply_source(
        "module invalid.ui\npage Broken { view { List(items: [],) { Text(\"x\") } } }\n",
    );
    if !matches!(compatible.outcome, HotReloadOutcome::AppliedStatePreserved)
        || !matches!(invalid.outcome, HotReloadOutcome::RejectedLastGood { .. })
    {
        bail!("UI session behavior did not satisfy hot-reload safety checks");
    }
    println!("UI session checks passed: valid update preserved state; invalid update retained last-good graph.");
    Ok(())
}

/// Compile and assemble one deterministic application payload. `.axiomapp`
/// is the reviewed Axiom application boundary consumed by platform packaging;
/// it is not a renamed host fixture or an editable generated project.
pub async fn handle_build(
    source: PathBuf,
    lock: PathBuf,
    target: String,
    out: Option<PathBuf>,
    development: bool,
) -> Result<()> {
    handle_build_with_packages(source, lock, target, out, development, None).await
}

pub async fn handle_build_with_packages(
    source: PathBuf,
    lock: PathBuf,
    target: String,
    out: Option<PathBuf>,
    development: bool,
    package_lock: Option<PathBuf>,
) -> Result<()> {
    let target = parse_target(&target)?;
    // --env/--instance: refuse an environment the frontend's infrastructure
    // projects do not declare, or whose outputs cannot be wired, before any
    // compilation or UI Host work.
    super::frontend_wiring::check_selected_environment(&lock)?;
    prepare_derived_extension_exports(&source, target)?;
    let result = if let Some(package_lock) = package_lock {
        let text = read_ui_source(&source)?;
        let result = axiom_ui::compile_ui_source_with_package_lock_at_path(
            &text,
            &source,
            &UiCompileOptions {
                target,
                lock_path: lock.clone(),
                asset_root: source.parent().map(Path::to_path_buf),
            },
            &package_lock,
        );
        print_diagnostics(&source, &result.diagnostics);
        if !result.is_valid() {
            bail!("Acore package-backed application build failed");
        }
        result
    } else {
        compile_path(&source, lock.clone(), target)?
    };
    let host = read_ui_host(target)?
        .filter(host_supports_delivery)
        .ok_or_else(|| anyhow::anyhow!(
            "AXIOM_UI_HOST_MISSING: install the current verified {} UI Host before building this application",
            target.as_str()
        ))?;
    let output = out.unwrap_or_else(|| default_application_artifact_path(&result, target));
    assemble_application_artifact(&source, &lock, target, &result, &host, &output, development)?;
    println!(
        "Built {} application artifact: {} (graph {}).",
        target.as_str(),
        output.display(),
        result.context.graph_revision
    );
    Ok(())
}

fn default_application_artifact_path(compilation: &UiCompilation, target: UiTarget) -> PathBuf {
    let module = compilation
        .ir
        .as_ref()
        .map(|ir| sanitize_artifact_name(&ir.module))
        .unwrap_or_else(|| "app".to_string());
    PathBuf::from("dist").join(format!("{module}-{}.axiomapp", target.as_str()))
}

fn sanitize_artifact_name(value: &str) -> String {
    let value = value
        .chars()
        .map(|character| {
            if character.is_ascii_alphanumeric() {
                character.to_ascii_lowercase()
            } else {
                '-'
            }
        })
        .collect::<String>();
    let value = value.trim_matches('-');
    if value.is_empty() {
        "app".to_string()
    } else {
        value.to_string()
    }
}

fn deterministic_json(value: &serde_json::Value) -> Result<Vec<u8>> {
    let mut bytes = serde_json::to_vec_pretty(value)?;
    bytes.push(b'\n');
    Ok(bytes)
}

fn add_artifact_file(
    files: &mut BTreeMap<String, Vec<u8>>,
    path: &str,
    bytes: Vec<u8>,
) -> Result<()> {
    let relative = Path::new(path);
    if relative.is_absolute()
        || !relative
            .components()
            .all(|part| matches!(part, Component::Normal(_)))
    {
        bail!("AXIOM_UI_ARTIFACT_PATH: unsafe application artifact path `{path}`");
    }
    if files.insert(path.to_string(), bytes).is_some() {
        bail!("AXIOM_UI_ARTIFACT_PATH: duplicate application artifact path `{path}`");
    }
    Ok(())
}

fn assemble_application_artifact(
    source: &Path,
    lock_path: &Path,
    target: UiTarget,
    compilation: &UiCompilation,
    host: &UiHostInstallation,
    output: &Path,
    development: bool,
) -> Result<()> {
    let ir = compilation
        .ir
        .as_ref()
        .context("valid application build has no UI IR")?;
    let build = compilation
        .virtual_build
        .as_ref()
        .context("valid application build has no virtual Lynx input")?;
    let extension_assembly = assemble_verified_extensions(source, compilation, target)?;
    let runtime_config =
        build_application_runtime_config_value(compilation, lock_path, &extension_assembly)?;
    let contracts = runtime_config["contracts"]
        .as_array()
        .cloned()
        .unwrap_or_default();
    let unsigned = contracts
        .iter()
        .filter(|&contract| !contract["verified"].as_bool().unwrap_or(false)).map(|contract| contract["localName"]
                    .as_str()
                    .unwrap_or("unknown")
                    .to_string())
        .collect::<Vec<_>>();
    if !unsigned.is_empty() && !development {
        bail!(
            "AXIOM_UI_UNSIGNED_RELEASE_INPUT: unsigned local contract(s) {} cannot enter a release artifact; publish them or rebuild with --development",
            unsigned.join(", ")
        );
    }
    let host_artifact = host
        .artifact
        .as_ref()
        .context("verified UI Host record has no artifact identity")?;
    let source_bytes = std::fs::read(source)
        .with_context(|| format!("cannot read application source {}", source.display()))?;
    let lock_sha256 = if ir.imports.is_empty() {
        None
    } else {
        Some(
            sha256_file(lock_path)
                .with_context(|| format!("cannot hash UI lock {}", lock_path.display()))?,
        )
    };
    let mut files = BTreeMap::new();
    add_artifact_file(
        &mut files,
        "runtime/config.json",
        deterministic_json(&runtime_config)?,
    )?;
    for (path, bytes) in &extension_assembly.files {
        add_artifact_file(&mut files, path, bytes.clone())?;
    }
    add_artifact_file(
        &mut files,
        "runtime/extensions/extension-lock.json",
        deterministic_json(&extension_assembly.lock)?,
    )?;
    let capabilities = serde_json::json!({
        "format": "axiom-app-capabilities/v1",
        "networkOrigins": contracts.iter().filter_map(|value| value["baseUrl"].as_str()).map(str::to_string)
            .chain(runtime_config["auth"]["issuer"].as_str().and_then(|issuer| reqwest::Url::parse(issuer).ok()).map(|url| url.origin().ascii_serialization()))
            .collect::<Vec<_>>(),
        "contracts": contracts.iter().map(|value| serde_json::json!({
            "name": value["localName"], "verified": value["verified"], "operations": value["operations"]
        })).collect::<Vec<_>>(),
        "extensions": extension_assembly.runtime_entries.iter().map(|value| serde_json::json!({
            "name": value["extension"], "exports": value["exports"], "target": value["target"],
            "verified": value["verified"], "moduleSha256": value["moduleSha256"],
            "effectiveAuthority": value["effectiveAuthority"],
        })).collect::<Vec<_>>(),
        "frontendProfile": {
            "registryVersion": PHASE2_CAPABILITY_REGISTRY_VERSION,
            "registrySha256": PHASE2_CAPABILITY_REGISTRY_SHA256,
            "lynxEngineCommit": PHASE2_PINNED_LYNX_COMMIT,
            "componentPackage": {
                "package": PHASE2_LYNX_UI_PACKAGE,
                "version": PHASE2_LYNX_UI_VERSION,
                "sourceCommit": PHASE2_LYNX_UI_SOURCE_COMMIT,
                "npmIntegrity": PHASE2_LYNX_UI_NPM_INTEGRITY,
            }
        }
    });
    add_artifact_file(
        &mut files,
        "reports/capabilities.json",
        deterministic_json(&capabilities)?,
    )?;
    let frontend_support = serde_json::json!({
        "format": "axiom-acore-frontend-support/v1",
        "registryVersion": PHASE2_CAPABILITY_REGISTRY_VERSION,
        "registrySha256": PHASE2_CAPABILITY_REGISTRY_SHA256,
        "target": target.as_str(),
        "capabilities": phase2_capability_registry().capabilities.iter().map(|capability| {
            let support = capability.acore_support(target)
                .expect("validated capability registry contains each application target");
            serde_json::json!({
                "id": capability.id,
                "kind": capability.kind,
                "name": capability.name,
                "acoreName": capability.acore_name,
                "status": support.status,
            })
        }).collect::<Vec<_>>()
    });
    add_artifact_file(
        &mut files,
        "reports/frontend-support.json",
        deterministic_json(&frontend_support)?,
    )?;

    let asset_root = source
        .parent()
        .filter(|path| !path.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    for asset in &ir.assets {
        let path = Path::new(&asset.path);
        if path.is_absolute()
            || !path
                .components()
                .all(|part| matches!(part, Component::Normal(_)))
        {
            bail!(
                "AXIOM_UI_ASSET_PATH: unsafe declared asset path {}",
                asset.path
            );
        }
        let bytes = asset.bytes(asset_root)?;
        if sha256_bytes(&bytes) != asset.sha256 {
            bail!(
                "AXIOM_UI_ASSET_CHANGED: declared asset {} changed after compilation",
                asset.path
            );
        }
        add_artifact_file(&mut files, &format!("assets/{}", asset.path), bytes)?;
    }

    if target == UiTarget::Web {
        for (name, bytes) in extract_web_host(host)? {
            add_artifact_file(&mut files, &name, bytes)?;
        }
        add_artifact_file(
            &mut files,
            "__axiom/app.json",
            web_model_with_runtime_config(compilation, false, runtime_config.clone())?,
        )?;
        for asset in &ir.assets {
            let bytes = asset.bytes(asset_root)?;
            add_artifact_file(&mut files, &format!("__axiom/assets/{}", asset.path), bytes)?;
        }
    } else {
        let host_path = host.host_root.join(&host_artifact.file);
        let host_bytes = std::fs::read(&host_path).with_context(|| {
            format!(
                "cannot read verified UI Host artifact {}",
                host_path.display()
            )
        })?;
        if sha256_bytes(&host_bytes) != host_artifact.sha256 {
            bail!("AXIOM_UI_HOST_TAMPERED: installed {} host artifact no longer matches its verified digest", target.as_str());
        }
        add_artifact_file(
            &mut files,
            if target == UiTarget::Ios {
                "platform/AxiomUIHost.app.zip"
            } else {
                "platform/AxiomUIHost.apk"
            },
            host_bytes,
        )?;
        let runtime_config_source = runtime_config_source(&runtime_config)?;
        let bundle = compile_virtual_lynx_bundle(
            build,
            &runtime_config_source,
            asset_root,
            target,
            compilation
                .ir
                .as_ref()
                .is_some_and(|ir| ir.program.required_contracts.is_some()),
        )?;
        add_artifact_file(
            &mut files,
            "payload/main.lynx.bundle",
            std::fs::read(bundle)?,
        )?;
    }

    let manifest = serde_json::json!({
        "format": "axiom-application/v1",
        "applicationId": ir.module,
        "target": target.as_str(),
        "mode": if development { "development" } else { "release" },
        "graphRevision": compilation.context.graph_revision,
        "entry": if target == UiTarget::Web { "index.html" } else { "payload/main.lynx.bundle" },
        "platformHost": if target == UiTarget::Web { serde_json::Value::Null } else if target == UiTarget::Ios { serde_json::json!("platform/AxiomUIHost.app.zip") } else { serde_json::json!("platform/AxiomUIHost.apk") },
        "runtimeAbiVersion": 1,
        "runtimeFacadeProtocolVersion": 1,
        "uiIrFormat": ir.format,
        "host": { "version": host_artifact.version, "variant": host_artifact.variant, "sha256": host_artifact.sha256,
            "toolchain": host.toolchain, "compatibility": host.compatibility },
        "unsignedContracts": unsigned,
        "extensionLock": "runtime/extensions/extension-lock.json",
        "extensions": extension_assembly.runtime_entries.clone(),
    });
    add_artifact_file(&mut files, "manifest.json", deterministic_json(&manifest)?)?;
    let mut provenance = serde_json::json!({
        "format": "axiom-application-provenance/v1",
        "sourceSha256": sha256_bytes(&source_bytes),
        "lockSha256": lock_sha256,
        "graphRevision": compilation.context.graph_revision,
        "cliVersion": env!("CARGO_PKG_VERSION"),
        "lynxEngineCommit": LYNX_ENGINE_COMMIT,
        "lynxEngineSource": LYNX_ENGINE_SOURCE,
        "frontendToolchainId": FRONTEND_TOOLCHAIN_ID,
        "bundleEngineVersion": if target == UiTarget::Web { serde_json::Value::Null } else { serde_json::json!(LYNX_BUNDLE_ENGINE_VERSION) },
        "frontendProfile": {
            "registryVersion": PHASE2_CAPABILITY_REGISTRY_VERSION,
            "registrySha256": PHASE2_CAPABILITY_REGISTRY_SHA256,
            "lynxEngineCommit": PHASE2_PINNED_LYNX_COMMIT,
            "componentPackage": {
                "package": PHASE2_LYNX_UI_PACKAGE,
                "version": PHASE2_LYNX_UI_VERSION,
                "sourceCommit": PHASE2_LYNX_UI_SOURCE_COMMIT,
                "npmIntegrity": PHASE2_LYNX_UI_NPM_INTEGRITY,
            }
        },
        "hostArtifactSha256": host_artifact.sha256,
        "extensionLockSha256": sha256_bytes(&deterministic_json(&extension_assembly.lock)?),
    });
    if let Some(graph) = &ir.component_contracts {
        let graph_bytes = deterministic_json(&serde_json::to_value(graph)?)?;
        let graph_sha = sha256_bytes(&graph_bytes);
        add_artifact_file(&mut files, "reports/component-contracts.json", graph_bytes)?;
        let style_bytes = deterministic_json(&serde_json::to_value(&ir.style_contracts)?)?;
        let style_sha = sha256_bytes(&style_bytes);
        add_artifact_file(&mut files, "reports/component-styles.json", style_bytes)?;
        provenance["componentContracts"] = serde_json::json!({"graph":"reports/component-contracts.json","graphSha256":graph_sha,"styles":"reports/component-styles.json","stylesSha256":style_sha,"irSha256":axiom_ui::inspector::ir_fingerprint(ir)?});
    }
    add_artifact_file(
        &mut files,
        "provenance.json",
        deterministic_json(&provenance)?,
    )?;
    let checksums = files
        .iter()
        .map(|(path, bytes)| format!("{}  {}", sha256_bytes(bytes), path))
        .collect::<Vec<_>>()
        .join("\n")
        + "\n";
    add_artifact_file(&mut files, "checksums.sha256", checksums.into_bytes())?;
    write_deterministic_zip(output, &files)
}

fn write_deterministic_zip(output: &Path, files: &BTreeMap<String, Vec<u8>>) -> Result<()> {
    if let Some(parent) = output.parent().filter(|path| !path.as_os_str().is_empty()) {
        std::fs::create_dir_all(parent)?;
    }
    let temporary = output.with_extension("axiomapp.tmp");
    let file = std::fs::File::create(&temporary)?;
    let mut archive = zip::ZipWriter::new(file);
    let options = zip::write::FileOptions::default()
        .compression_method(zip::CompressionMethod::Deflated)
        .last_modified_time(zip::DateTime::default())
        .unix_permissions(0o644);
    for (path, bytes) in files {
        archive.start_file(path, options)?;
        archive.write_all(bytes)?;
    }
    archive.finish()?.sync_all()?;
    std::fs::rename(&temporary, output)?;
    Ok(())
}

// The canonical frontend workflow relocates recognized locks into `.axiom`.
// An existing project lock is authoritative: corruption must be diagnosed,
// never silently retried as an unpackaged compilation.
fn default_component_package_lock(source: &Path) -> Option<PathBuf> {
    let source = canonical_or_original(source);
    let root = axiom_lib::project_state::root(&source);
    let lock = axiom_lib::project_state::read_path(&root, "AxiomPackages.lock");
    lock.is_file().then_some(lock)
}

fn compile_path(source: &Path, lock: PathBuf, target: UiTarget) -> Result<UiCompilation> {
    let result = compile_path_unchecked(source, lock, target)?;
    if !result.is_valid() {
        print_diagnostics(source, &result.diagnostics);
        bail!(
            "Acore UI check failed with {} diagnostic(s)",
            result.diagnostics.len()
        );
    }
    print_diagnostics(source, &result.diagnostics);
    Ok(result)
}

/// X7c build seam (w1-d2 item 5): an extension whose `AxiomDeps.toml` table
/// omits both `exports` and `interface` gets its exports from the guest at
/// build time. Before Acore that binds it is compiled, build (or reuse the
/// cached build of) every such extension whose exports are not yet recorded
/// in `AxiomDeps.lock`, or whose entry is stale; the build records them.
fn prepare_derived_extension_exports(source: &Path, target: UiTarget) -> Result<()> {
    let root = source
        .parent()
        .filter(|path| !path.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let deps = root.join("AxiomDeps.toml");
    if !deps.is_file() {
        return Ok(());
    }
    let Ok(manifest) = axiom_lib::extension_source::read_extension_source_manifest(&deps) else {
        // Not an extension manifest; the UI compiler reports its own errors.
        return Ok(());
    };
    let derived = axiom_lib::extension_source::derive_extension_exports(&deps).unwrap_or_default();
    let package = package_target(target);
    for (alias, reference) in &manifest.extensions {
        if !reference.exports.is_empty()
            || reference.interface.is_some()
            || derived.contains_key(alias)
            || !reference.targets.contains(&package)
        {
            continue;
        }
        build_source_extension(&SourceBuildOptions {
            deps: deps.clone(),
            alias: alias.clone(),
            output_root: PathBuf::from(".axiom/extensions"),
            target: package,
            clean: false,
        })
        .with_context(|| {
            format!("AXIOM_EXTENSION_SOURCE_BUILD: build `{alias}` to derive its exports (AxiomDeps.toml lists neither `exports` nor `interface`)")
        })?;
    }
    Ok(())
}

fn compile_path_unchecked(source: &Path, lock: PathBuf, target: UiTarget) -> Result<UiCompilation> {
    prepare_derived_extension_exports(source, target)?;
    let lock = if lock == Path::new(".axiom/axiom.ui.lock.json") {
        axiom_lib::project_state::ui_lock(&axiom_lib::project_state::root(source))
    } else {
        lock
    };
    let text = read_ui_source(source)?;
    let options = UiCompileOptions {
        target,
        lock_path: lock,
        asset_root: source.parent().map(Path::to_path_buf),
    };
    let result = match default_component_package_lock(source) {
        Some(packages) => axiom_ui::compile_ui_source_with_package_lock_at_path(
            &text, source, &options, &packages,
        ),
        None => compile_ui_source_at_path(&text, source, &options),
    };
    Ok(result)
}

fn apply_path(session: &mut UiDevelopmentSession, source: &Path) -> Result<HotReloadEvent> {
    let text = read_ui_source(source)?;
    Ok(session.apply_source(&text))
}

fn read_ui_source(source: &Path) -> Result<String> {
    if source.exists() {
        let root = source
            .parent()
            .filter(|path| !path.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new("."));
        axiom_lib::compiler_sandbox::check_source_path(root, source)?;
    }
    match std::fs::read_to_string(source) {
        Ok(text) => Ok(text),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            let parent = source
                .parent()
                .filter(|parent| !parent.as_os_str().is_empty())
                .unwrap_or_else(|| Path::new("."));
            let available = std::fs::read_dir(parent)
                .ok()
                .into_iter()
                .flatten()
                .filter_map(|entry| entry.ok())
                .map(|entry| entry.path())
                .filter(|path| {
                    path.extension()
                        .is_some_and(|extension| extension == "acore")
                })
                .filter_map(|path| {
                    path.file_name()
                        .map(|name| name.to_string_lossy().into_owned())
                })
                .collect::<Vec<_>>();
            if available.is_empty() {
                bail!("UI source {} does not exist", source.display());
            }
            let mut available = available;
            available.sort();
            bail!(
                "UI source {} does not exist. Available Acore file(s): {}",
                source.display(),
                available.join(", ")
            );
        }
        Err(error) => {
            Err(error).with_context(|| format!("cannot read UI source {}", source.display()))
        }
    }
}

fn parse_target(target: &str) -> Result<UiTarget> {
    match target {
        "ios" => Ok(UiTarget::Ios),
        "android" => Ok(UiTarget::Android),
        "web" => Ok(UiTarget::Web),
        _ => bail!("UI target must be `ios`, `android`, or `web`"),
    }
}

fn print_diagnostics(source: &Path, diagnostics: &[axiom_ui::UiDiagnostic]) {
    for diagnostic in diagnostics {
        let diagnostic_source = diagnostic
            .source_path
            .as_deref()
            .map(|path| source.parent().unwrap_or_else(|| Path::new(".")).join(path))
            .unwrap_or_else(|| source.to_path_buf());
        // w1-p D2: `file:line:column` for people; `--json` output keeps the
        // byte spans. An offset that does not fit the file (unreadable, or a
        // span outside it) is printed as before, `file:@byte`.
        let location = std::fs::read_to_string(&diagnostic_source)
            .ok()
            .and_then(|text| line_column(&text, diagnostic.span.start))
            .map_or_else(
                || format!("@{}", diagnostic.span.start),
                |(line, column)| format!("{line}:{column}"),
            );
        eprintln!(
            "{}:{}:{}: {} {}",
            diagnostic_source.display(),
            location,
            diagnostic.code,
            match diagnostic.severity {
                axiom_ui::UiDiagnosticSeverity::Error => "error",
                axiom_ui::UiDiagnosticSeverity::Warning => "warning",
            },
            diagnostic.message
        );
    }
}

/// 1-based line and column (in characters) of a byte offset, or `None` when
/// the offset is past the end or not on a character boundary.
pub(crate) fn line_column(text: &str, offset: usize) -> Option<(usize, usize)> {
    if offset > text.len() || !text.is_char_boundary(offset) {
        return None;
    }
    let before = &text[..offset];
    let line = before.matches('\n').count() + 1;
    let column = before.rsplit('\n').next().unwrap_or("").chars().count() + 1;
    Some((line, column))
}

fn report_reload(event: &HotReloadEvent) {
    let outcome = match &event.outcome {
        HotReloadOutcome::InitialLoad => "initial virtual graph ready".to_string(),
        // This describes compiler compatibility. Native delivery separately
        // verifies the mounted host's capture/restore acknowledgement.
        HotReloadOutcome::AppliedStatePreserved => {
            "applied; graph is compatible with state preservation".to_string()
        }
        HotReloadOutcome::AppliedStateReset { reason } => format!("applied; state reset: {reason}"),
        HotReloadOutcome::FullReloadRequired { reason } => {
            format!("full reload required: {reason}")
        }
        HotReloadOutcome::RejectedLastGood { last_good_revision } => format!(
            "rejected; last-good graph retained ({})",
            last_good_revision.as_deref().unwrap_or("none")
        ),
    };
    if ui_debug_enabled() {
        println!(
            "UI reload #{} {} · {}",
            event.sequence, event.graph_revision, outcome
        );
    } else {
        let label = match event.outcome {
            HotReloadOutcome::InitialLoad => "UI compiled",
            HotReloadOutcome::RejectedLastGood { .. } => {
                "UI edit rejected; showing last good version"
            }
            _ => "UI updated",
        };
        println!("{label} (#{}).", event.sequence);
    }
    for diagnostic in &event.diagnostics {
        println!("{} {}", diagnostic.code, diagnostic.message);
    }
}

/// Filesystem notifications are advisory. A graph revision is authoritative,
/// so duplicate editor events must not result in duplicate native delivery.
fn observe_graph_revision(last_observed: &mut String, next: &str) -> bool {
    if last_observed == next {
        return false;
    }
    *last_observed = next.to_owned();
    true
}

fn print_json<T: Serialize>(value: &T) {
    println!(
        "{}",
        serde_json::to_string_pretty(value).expect("serializable CLI response")
    );
}

fn write_new(path: &Path, contents: &str) -> Result<()> {
    if path.exists() {
        bail!("refusing to overwrite {}", path.display());
    }
    std::fs::write(path, contents).with_context(|| format!("cannot create {}", path.display()))
}

fn canonical_or_original(path: &Path) -> PathBuf {
    path.canonicalize().unwrap_or_else(|_| path.to_path_buf())
}

fn watch_parent(watcher: &mut RecommendedWatcher, path: &Path) -> Result<()> {
    let requested = nonempty_parent(path);
    let mut parent = requested;
    while !parent.is_dir() {
        let next = nonempty_parent(parent);
        if next == parent {
            bail!("UI watch input has no existing parent: {}", path.display());
        }
        parent = next;
    }
    watcher.watch(
        parent,
        if parent == requested {
            RecursiveMode::NonRecursive
        } else {
            RecursiveMode::Recursive
        },
    )?;
    Ok(())
}

fn component_package_input_paths(lock: Option<&Path>) -> Result<Vec<PathBuf>> {
    let Some(path) = lock else {
        return Ok(Vec::new());
    };
    let root = axiom_lib::package_resolver::locked_artifact_directory(path).canonicalize()?;
    let locked = axiom_lib::package_resolver::read_package_lock(path)?;
    if locked.packages.len() > 4096 {
        bail!("PK_GRAPH_BOUND");
    }
    let mut paths = vec![canonical_or_original(path)];
    for package in locked.packages.values().filter(|package| {
        matches!(
            package.kind,
            axiom_lib::package::PackageKind::ComponentLibrary
                | axiom_lib::package::PackageKind::Theme
        )
    }) {
        let input = root.join(&package.artifact);
        if let Ok(actual) = input.canonicalize() {
            if !actual.starts_with(&root) {
                bail!("PK_SOURCE_ESCAPE");
            }
            paths.push(actual);
        } else {
            paths.push(input);
        }
    }
    paths.sort();
    paths.dedup();
    Ok(paths)
}
fn watch_component_package_inputs(
    watcher: &mut RecommendedWatcher,
    lock: Option<&Path>,
    asset_root: &Path,
) -> Result<Vec<PathBuf>> {
    let paths = component_package_input_paths(lock)?;
    if let Some(lock) = lock {
        let root = axiom_lib::package_resolver::locked_artifact_directory(lock).canonicalize()?;
        if !root.starts_with(asset_root.canonicalize()?) {
            watcher.watch(&root, RecursiveMode::Recursive)?;
        }
    }
    // Component artifacts stay under this exact lock root. Watch that one
    // declared directory once; metadata changes refresh finite input paths
    // without resolving/updating versions or accumulating per-edit listeners.
    Ok(paths)
}

fn watch_frontend_dependency_paths(
    watcher: &mut RecommendedWatcher,
    dependencies: &[PathBuf],
    asset_root: &Path,
) -> Result<()> {
    let asset_root = canonical_or_original(asset_root);
    let mut watched = HashSet::new();
    for dependency in dependencies {
        let dependency = canonical_or_original(dependency);
        if dependency.starts_with(&asset_root) {
            continue;
        }
        let (path, mode) = if dependency.is_dir() {
            (dependency, RecursiveMode::Recursive)
        } else {
            (
                nonempty_parent(&dependency).to_path_buf(),
                RecursiveMode::NonRecursive,
            )
        };
        if watched.insert(path.clone()) {
            watcher.watch(&path, mode)?;
        }
    }
    Ok(())
}

fn frontend_dependency_changed(path: &Path, dependencies: &[PathBuf]) -> bool {
    dependencies.iter().any(|dependency| {
        same_path(path, dependency) || (dependency.is_dir() && path.starts_with(dependency))
    })
}

fn nonempty_parent(path: &Path) -> &Path {
    path.parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."))
}

fn watch_ui_source_root(watcher: &mut RecommendedWatcher, root: &Path) -> Result<()> {
    watcher.watch(root, RecursiveMode::Recursive)?;
    Ok(())
}

fn declared_ui_input_path(session: &UiDevelopmentSession, asset_root: &Path, path: &Path) -> bool {
    let path = canonical_or_original(path);
    let root = canonical_or_original(asset_root);
    let Ok(relative) = path.strip_prefix(&root) else {
        return false;
    };
    let Some(ir) = session
        .last_good()
        .and_then(|compilation| compilation.ir.as_ref())
    else {
        return false;
    };
    ir.assets
        .iter()
        .any(|asset| Path::new(&asset.path) == relative)
        || ir
            .stylesheets
            .iter()
            .flat_map(|stylesheet| &stylesheet.imports)
            .any(|import| Path::new(&import.path) == relative)
        || ir
            .local_modules
            .iter()
            .any(|module| Path::new(&module.path) == relative)
}

fn same_path(left: &Path, right: &Path) -> bool {
    canonical_or_original(left) == canonical_or_original(right)
}

fn version_at_least(actual: &str, minimum: &str) -> bool {
    fn parts(value: &str) -> Option<[u64; 3]> {
        let value = value.trim_start_matches('v');
        let mut parts = value.split('.').map(|part| part.parse::<u64>().ok());
        Some([
            parts.next()??,
            parts.next().unwrap_or(Some(0))?,
            parts.next().unwrap_or(Some(0))?,
        ])
    }
    match (parts(actual), parts(minimum)) {
        (Some(actual), Some(minimum)) => actual >= minimum,
        _ => false,
    }
}

fn host_protocol_minimum(target: UiTarget) -> &'static str {
    match target {
        UiTarget::Ios => IOS_HOST_PROTOCOL_MINIMUM,
        UiTarget::Android => ANDROID_HOST_PROTOCOL_MINIMUM,
        UiTarget::Web => WEB_HOST_PROTOCOL_MINIMUM,
    }
}

fn host_supports_delivery(host: &UiHostInstallation) -> bool {
    host.delivery_adapter_ready
        && host
            .artifact
            .as_ref()
            .is_some_and(|artifact| match host.target.as_str() {
                "ios" => {
                    artifact.variant == "simulator"
                        && version_at_least(&artifact.version, IOS_HOST_PROTOCOL_MINIMUM)
                }
                "android" => {
                    artifact.variant == "emulator"
                        && version_at_least(&artifact.version, ANDROID_HOST_PROTOCOL_MINIMUM)
                }
                "web" => {
                    artifact.variant == "browser"
                        && version_at_least(&artifact.version, WEB_HOST_PROTOCOL_MINIMUM)
                }
                _ => false,
            })
}

fn deliver_last_good(
    session: &UiDevelopmentSession,
    host: &UiHostInstallation,
    event: &HotReloadEvent,
    source: &Path,
    lock_path: &Path,
    asset_root: &Path,
) -> Result<()> {
    if let HotReloadOutcome::RejectedLastGood { last_good_revision } = &event.outcome {
        if last_good_revision.is_some() {
            println!(
                "Native UI retained the prior last-good bundle; the invalid edit was not delivered."
            );
        } else {
            println!(
                "Native UI was not launched because the initial source did not compile. Fix the diagnostics above and save to retry."
            );
        }
        return Ok(());
    }
    if !host_supports_delivery(host) {
        bail!(
            "AXIOM_UI_HOST_UPGRADE_REQUIRED: install a current Axiom UI Host for native delivery"
        );
    }
    let compilation = session.last_good().ok_or_else(|| {
        anyhow::anyhow!("no valid virtual UI build is available for native delivery")
    })?;
    let build = compilation.virtual_build.as_ref().ok_or_else(|| {
        anyhow::anyhow!("the last-good UI compilation has no virtual ReactLynx build")
    })?;
    let target = compilation
        .ir
        .as_ref()
        .expect("valid native delivery has UI IR")
        .target;
    let extension_assembly = assemble_verified_extensions(source, compilation, target)?;
    let runtime_config_value = development_runtime_config_value(
        source,
        compilation,
        lock_path,
        &extension_assembly,
        target,
    )?;
    let runtime_config_fingerprint = sha256_bytes(&deterministic_json(&runtime_config_value)?);
    let runtime_config = runtime_config_source(&runtime_config_value)?;
    let bundle = compile_virtual_lynx_bundle(
        build,
        &runtime_config,
        asset_root,
        target,
        compilation
            .ir
            .as_ref()
            .is_some_and(|ir| ir.program.required_contracts.is_some()),
    )?;
    let acknowledgement = match host.target.as_str() {
        "ios" => deliver_ios_simulator_bundle(
            host,
            &bundle,
            event,
            matches!(event.outcome, HotReloadOutcome::InitialLoad),
            &runtime_config_fingerprint,
            &extension_assembly.files,
        )?,
        "android" => deliver_android_emulator_bundle(
            host,
            &bundle,
            event,
            matches!(event.outcome, HotReloadOutcome::InitialLoad),
            &runtime_config_fingerprint,
            &android_loopback_base_urls(&runtime_config_value),
            &extension_assembly.files,
        )?,
        other => bail!("AXIOM_UI_TARGET_UNSUPPORTED: no native delivery adapter for {other}"),
    };
    let target_name = if host.target == "android" {
        "Android Emulator"
    } else {
        "iOS Simulator"
    };
    match acknowledgement {
        IosDeliveryAcknowledgement::AppliedStatePreserved if ui_debug_enabled() => println!(
            "Native UI delivery #{} acknowledged by the {}. The running host stayed open and preserved compatible page state.", event.sequence, target_name
        ),
        IosDeliveryAcknowledgement::AppliedStateReset { ref reason } if ui_debug_enabled() => println!(
            "Native UI delivery #{} acknowledged by the {}. The running host stayed open; page state reset: {}.", event.sequence, target_name, reason
        ),
        IosDeliveryAcknowledgement::AppliedStatePreserved => {
            println!("Updated {target_name}; page state preserved.")
        }
        IosDeliveryAcknowledgement::AppliedStateReset { .. } => {
            println!("Updated {target_name}.")
        }
    }
    Ok(())
}

/// Run a verified target member directly from an `.axiomapp`. The archive is
/// never expanded into the developer workspace. Only the two files required
/// by native platform tools are materialized in a content-addressed opaque
/// cache because `simctl install` and `adb install` require filesystem paths.
#[allow(clippy::too_many_arguments)]
pub(crate) fn run_packaged_native_application(
    target: UiTarget,
    archive_sha256: &str,
    application_id: &str,
    graph_revision: &str,
    host_version: &str,
    host_variant: &str,
    host_sha256: &str,
    files: &HashMap<String, Vec<u8>>,
) -> Result<()> {
    if !matches!(target, UiTarget::Ios | UiTarget::Android) {
        bail!("AXIOM_APP_TARGET: packaged native runner requires ios or android");
    }
    let host_entry = if target == UiTarget::Ios {
        "platform/AxiomUIHost.app.zip"
    } else {
        "platform/AxiomUIHost.apk"
    };
    let host_bytes = files
        .get(host_entry)
        .with_context(|| format!("AXIOM_APP_CONTENT: missing `{host_entry}`"))?;
    if sha256_bytes(host_bytes) != host_sha256 {
        bail!("AXIOM_APP_HOST_TAMPERED: embedded host does not match manifest identity");
    }
    let bundle_bytes = files
        .get("payload/main.lynx.bundle")
        .context("AXIOM_APP_CONTENT: native artifact has no payload/main.lynx.bundle")?;
    let cache = application_cache_root()?
        .join("runtime")
        .join(archive_sha256)
        .join(target.as_str());
    std::fs::create_dir_all(&cache)?;
    let host_file_name = if target == UiTarget::Ios {
        "AxiomUIHost.app.zip"
    } else {
        "AxiomUIHost.apk"
    };
    let host_path = cache.join(host_file_name);
    let bundle_path = cache.join("main.lynx.bundle");
    std::fs::write(&host_path, host_bytes)?;
    std::fs::write(&bundle_path, bundle_bytes)?;
    let extension_files = files
        .iter()
        .filter(|(path, _)| path.starts_with("runtime/extensions/"))
        .map(|(path, bytes)| (path.clone(), bytes.clone()))
        .collect::<BTreeMap<_, _>>();
    let manifest: serde_json::Value = serde_json::from_slice(
        files
            .get("manifest.json")
            .context("AXIOM_APP_MANIFEST: packaged native application has no manifest.json")?,
    )?;
    let host = UiHostInstallation {
        format: "axiom-ui-host/v1".into(),
        target: target.as_str().into(),
        host_root: cache,
        artifact: Some(UiHostArtifact {
            version: host_version.into(),
            variant: host_variant.into(),
            file: host_file_name.into(),
            sha256: host_sha256.into(),
        }),
        delivery_adapter_ready: true,
        toolchain: serde_json::from_value(manifest["host"]["toolchain"].clone())?,
        compatibility: serde_json::from_value(manifest["host"]["compatibility"].clone())?,
    };
    if !host_supports_delivery(&host) {
        bail!(
            "AXIOM_APP_HOST_INCOMPATIBLE: packaged {} host {} ({}) does not satisfy protocol minimum {}",
            target.as_str(),
            host_version,
            host_variant,
            host_protocol_minimum(target)
        );
    }
    let event = HotReloadEvent {
        sequence: 1,
        graph_revision: graph_revision.into(),
        outcome: HotReloadOutcome::InitialLoad,
        changed_semantic_ids: Vec::new(),
        diagnostics: Vec::new(),
    };
    let acknowledgement = if target == UiTarget::Ios {
        let runtime_config: serde_json::Value = serde_json::from_slice(
            files
                .get("runtime/config.json")
                .context("AXIOM_APP_CONTENT: missing runtime/config.json")?,
        )?;
        let runtime_config_fingerprint = sha256_bytes(&deterministic_json(&runtime_config)?);
        deliver_ios_simulator_bundle(
            &host,
            &bundle_path,
            &event,
            true,
            &runtime_config_fingerprint,
            &extension_files,
        )?
    } else {
        let runtime_config: serde_json::Value = serde_json::from_slice(
            files
                .get("runtime/config.json")
                .context("AXIOM_APP_CONTENT: missing runtime/config.json")?,
        )?;
        let base_urls = runtime_config["contracts"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|contract| contract["baseUrl"].as_str().map(str::to_string))
            .collect::<Vec<_>>();
        let runtime_config_fingerprint = sha256_bytes(&deterministic_json(&runtime_config)?);
        deliver_android_emulator_bundle(
            &host,
            &bundle_path,
            &event,
            true,
            &runtime_config_fingerprint,
            &base_urls,
            &extension_files,
        )?
    };
    let reset = matches!(
        acknowledgement,
        IosDeliveryAcknowledgement::AppliedStateReset { .. }
    );
    println!(
        "Running packaged application `{application_id}` on {}{}.",
        target.as_str(),
        if reset { " (initial state loaded)" } else { "" }
    );
    Ok(())
}

fn axiom_ui_cache_base() -> Result<PathBuf> {
    if let Some(root) = std::env::var_os("AXIOM_UI_CACHE_ROOT") {
        let root = PathBuf::from(root);
        if !root.is_absolute() {
            bail!("AXIOM_UI_CACHE_ROOT must be an absolute path");
        }
        return Ok(root);
    }
    if let Ok(exe) = std::env::current_exe() {
        if let Some(parent) = exe.parent() {
            let bundled = parent.join("ui-cache");
            if bundled.is_dir() {
                return Ok(bundled);
            }
        }
    }
    Ok(dirs::cache_dir()
        .ok_or_else(|| anyhow::anyhow!("cannot determine local cache directory"))?
        .join("axiom"))
}

pub(crate) fn application_cache_root() -> Result<PathBuf> {
    Ok(axiom_ui_cache_base()?.join("applications"))
}

fn ui_cache_root() -> Result<PathBuf> {
    Ok(axiom_ui_cache_base()?.join("ui"))
}

/// The `[auth.environments.<name>]` that `axiom run` and `axiom build` bake into
/// the runtime configuration (`--auth-environment`, default `development`).
static AUTH_ENVIRONMENT: std::sync::OnceLock<String> = std::sync::OnceLock::new();

pub fn set_auth_environment(name: Option<String>) -> Result<()> {
    if let Some(name) = name {
        AUTH_ENVIRONMENT
            .set(name)
            .map_err(|_| anyhow::anyhow!("--auth-environment is selected once per command"))?;
    }
    Ok(())
}

fn auth_environment() -> &'static str {
    AUTH_ENVIRONMENT
        .get()
        .map(String::as_str)
        .unwrap_or(axiom_lib::deps_manifest::DEFAULT_AUTH_ENVIRONMENT)
}

/// The `[auth]` block governing a frontend whose lock is `lock_path`: the
/// nearest `AxiomDeps.toml` above the lock (development locks live under
/// `.axiom/dev`).
fn auth_manifest(lock_path: &Path) -> Result<(PathBuf, axiom_lib::deps_manifest::AuthDeclaration)> {
    let start = if lock_path.is_absolute() {
        lock_path.to_path_buf()
    } else {
        std::env::current_dir()?.join(lock_path)
    };
    for directory in start.ancestors().skip(1).take(4) {
        let candidate = directory.join("AxiomDeps.toml");
        if !candidate.is_file() {
            continue;
        }
        let source = std::fs::read_to_string(&candidate)
            .with_context(|| format!("read {}", candidate.display()))?;
        let manifest = axiom_lib::deps_manifest::parse_axiom_deps_v2(&source)
            .with_context(|| format!("AXIOM_UI_AUTH: {}", candidate.display()))?;
        if let Some(auth) = manifest.auth {
            return Ok((candidate, auth));
        }
    }
    bail!("AXIOM_UI_AUTH: `use auth` requires an [auth] block in the frontend AxiomDeps.toml")
}

/// The managed-auth runtime configuration of one environment. Public values
/// only: issuer, audience, redirect and logout URIs, storage mode and the
/// contract namespaces whose endpoints receive the access token.
fn auth_runtime_config(
    import: &axiom_ui::UiContractImport,
    lock_path: &Path,
    environment: &str,
) -> Result<serde_json::Value> {
    let (manifest, auth) = auth_manifest(lock_path)?;
    let selected = auth.environments.get(environment).with_context(|| {
        format!(
            "AXIOM_UI_AUTH: {} has no [auth.environments.{environment}]; choose one with --auth-environment",
            manifest.display()
        )
    })?;
    // The host refuses a configuration whose contract key or identity differs
    // from the program's import, so both follow the version the program selected.
    let (contract_key, identity) = if axiom_ui::auth_contract::is_v2(import) {
        (axiom_ui::auth_contract::CONTRACT_KEY_V2, axiom_ui::auth_contract::identity_v2())
    } else {
        (axiom_ui::auth_contract::CONTRACT_KEY, axiom_ui::auth_contract::identity())
    };
    if import.alias != contract_key || import.artifact_sha256 != identity {
        bail!(
            "AXIOM_UI_AUTH: the program imports `{}` with an identity this CLI does not embed; rebuild it with this CLI",
            import.alias
        );
    }
    Ok(serde_json::json!({
        "format": "acore-auth-config/v1",
        "provider": auth.provider,
        "localName": import.local_name,
        "contractKey": contract_key,
        "identity": identity,
        "environment": environment,
        "issuer": selected.issuer,
        "audience": selected.effective_audience(),
        "redirectUri": auth.redirect_uri(environment),
        "callbackPath": auth.callback_path,
        "logoutUri": selected.logout_uri,
        "storage": auth.storage.as_str(),
        "contracts": auth.contracts,
    }))
}

/// Turn selected lock entries into compiler-owned runtime configuration.
/// Every local artifact is pinned by hash. Cloud-released artifacts additionally
/// carry and verify their signature/public key; unsigned local artifacts remain
/// available for development and are visibly marked as unverified.
fn build_verified_runtime_config_value(
    compilation: &UiCompilation,
    lock_path: &Path,
) -> Result<serde_json::Value> {
    let ir = compilation.ir.as_ref().ok_or_else(|| {
        anyhow::anyhow!("AXIOM_UI_RUNTIME_IR: valid native delivery requires compiled UI IR")
    })?;
    let mut contracts = Vec::new();
    if ir.target != UiTarget::Web && ir.imports.iter().any(axiom_ui::auth_contract::is_builtin) {
        bail!("ACORE_AUTH_HOST_UNSUPPORTED: managed auth (axiom.auth/v1 and v2) runs only on the web host; native Lynx, Flutter and Swift hosts refuse it");
    }
    let auth = ir
        .imports
        .iter()
        .find(|import| axiom_ui::auth_contract::is_builtin(import))
        .map(|import| auth_runtime_config(import, lock_path, auth_environment()))
        .transpose()?;
    if ir.imports.iter().any(|import| !axiom_ui::auth_contract::is_builtin(import)) {
        // `baseUrlFrom` entries are wired here, per selected environment
        // (part 50 §7.3); the lock itself keeps the reference text.
        let (lock, wiring) = super::frontend_wiring::read_lock_for_build(lock_path)?;
        let root = lock_path.parent().unwrap_or_else(|| Path::new("."));
        for import in ir.imports.iter().filter(|import| !axiom_ui::auth_contract::is_builtin(import)) {
            let locked = lock.contracts.get(&import.alias).with_context(|| {
                format!(
                    "AXIOM_UI_RUNTIME_LOCK: imported contract `{}` is not present in {}",
                    import.alias,
                    lock_path.display()
                )
            })?;
            if !(1..=3).contains(&locked.min_runtime_version) {
                bail!(
                    "AXIOM_UI_CONTRACT_READER: contract `{}` requires unsupported reader {}",
                    import.alias,
                    locked.min_runtime_version
                );
            }
            let artifact_path = locked_ui_input(root, &locked.artifact, "artifact")?;
            let artifact = std::fs::read(&artifact_path).with_context(|| {
                format!(
                    "AXIOM_UI_RUNTIME_LOCK: read locked artifact {}",
                    artifact_path.display()
                )
            })?;
            if sha256_bytes(&artifact) != locked.artifact_sha256 {
                bail!("AXIOM_UI_RUNTIME_LOCK: locked artifact digest mismatch for contract `{}`; resolve and review the lock again", import.alias);
            }
            let (signature, public_key, verified) = match (
                &locked.signature,
                &locked.public_key,
                &locked.signature_sha256,
                &locked.public_key_sha256,
            ) {
                (Some(signature), Some(public_key), Some(signature_hash), Some(public_key_hash)) => {
                    if sha256_bytes(signature.as_bytes()) != *signature_hash
                        || sha256_bytes(public_key.as_bytes()) != *public_key_hash
                    {
                        bail!("AXIOM_UI_RUNTIME_LOCK: signed proof digest mismatch for contract `{}`; resolve and review the lock again", import.alias);
                    }
                    verify_locked_artifact_bytes(&artifact, &locked.artifact_sha256, signature, public_key)
                        .with_context(|| format!("AXIOM_UI_RUNTIME_VERIFY: verify contract `{}`", import.alias))?;
                    (signature.clone(), public_key.clone(), true)
                }
                (None, None, None, None) => (String::new(), String::new(), false),
                _ => bail!("AXIOM_UI_RUNTIME_LOCK: contract `{}` has incomplete signature metadata; resolve its manifest again", import.alias),
            };
            let operations = locked.operations.iter().map(|operation| serde_json::json!({
                "name": operation.name,
                "endpointId": operation.endpoint_id,
                "method": operation.method,
                "path": operation.path,
                "kind": match &operation.kind { UiOperationKind::Query => "query", UiOperationKind::Mutation => "mutation", UiOperationKind::Stream => "stream" },
                "cacheIdentity": operation.cache_identity,
                "schema": operation.schema,
                "requestProjection": operation.request_projection,
                "invalidates": operation.invalidates,
            })).collect::<Vec<_>>();
            let mut contract = serde_json::json!({
                "localName": import.local_name,
                "namespace": import.alias,
                "minRuntimeVersion": locked.min_runtime_version,
                "baseUrl": locked.base_url,
                "artifactBase64": BASE64.encode(artifact),
                "signature": signature,
                "publicKey": public_key,
                "verified": verified,
                "expectedSha256": locked.artifact_sha256,
                "operations": operations,
            });
            // Provenance of a wired base URL: {alias, environment, instance?,
            // output, outputsSha256}. Absent for a literal baseUrl.
            if let Some(provenance) = wiring.get(&import.alias) {
                contract["baseUrlFrom"] = serde_json::to_value(provenance)?;
            }
            contracts.push(contract);
        }
    }
    // The virtual compiler output has no artifact bytes or authority lock.
    // Application assembly replaces this empty list with verified, embedded
    // extension facts. Keeping the source-only default empty means a direct
    // virtual graph can never accidentally grant a sandbox invocation.
    if let Some(auth) = &auth {
        let known = contracts
            .iter()
            .filter_map(|contract| contract["namespace"].as_str())
            .collect::<BTreeSet<_>>();
        for alias in auth["contracts"].as_array().into_iter().flatten().filter_map(|a| a.as_str()) {
            if !known.contains(alias) {
                bail!("AXIOM_UI_AUTH: [auth].contracts names `{alias}`, which this program does not import");
            }
        }
        return Ok(serde_json::json!({ "contracts": contracts, "extensions": [], "auth": auth }));
    }
    Ok(serde_json::json!({ "contracts": contracts, "extensions": [] }))
}

#[derive(Clone)]
struct VerifiedExtensionAssembly {
    runtime_entries: Vec<serde_json::Value>,
    files: BTreeMap<String, Vec<u8>>,
    lock: serde_json::Value,
}

fn package_target(target: UiTarget) -> PackageTarget {
    match target {
        UiTarget::Android => PackageTarget::Android,
        UiTarget::Ios => PackageTarget::Ios,
        UiTarget::Web => PackageTarget::Web,
    }
}

fn frontend_profile(target: UiTarget) -> axiom_extension_host::HostProfile {
    match target {
        UiTarget::Android => HostProfile::android(),
        UiTarget::Ios => HostProfile::ios(),
        UiTarget::Web => HostProfile::web(),
    }
}

/// Resolve every imported extension only from a signed release workflow and
/// stage content-addressed bytes for one application target. A local Rust
/// source build is permitted only as a reproducibility check: its module hash
/// must equal the separately signed release selected by the workflow. Building
/// source never creates authority, a release signature, or an executable
/// fallback.
fn assemble_verified_extensions(
    source: &Path,
    compilation: &UiCompilation,
    target: UiTarget,
) -> Result<VerifiedExtensionAssembly> {
    let ir = compilation
        .ir
        .as_ref()
        .context("valid extension assembly requires compiled UI IR")?;
    if ir.extension_imports.is_empty() {
        return Ok(VerifiedExtensionAssembly {
            runtime_entries: Vec::new(),
            files: BTreeMap::new(),
            lock: serde_json::json!({
                "format": "axiom-application-extension-lock/v1",
                "target": target.as_str(),
                "extensions": [],
            }),
        });
    }
    let root = source
        .parent()
        .filter(|path| !path.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let workflow = root.join("AxiomExtensions.toml");
    if !workflow.is_file() {
        let aliases = ir
            .extension_imports
            .iter()
            .map(|value| value.alias.as_str())
            .collect::<BTreeSet<_>>()
            .into_iter()
            .collect::<Vec<_>>()
            .join(", ");
        bail!(
            "AXIOM_EXTENSION_WORKFLOW_MISSING: {} imports extension(s) {aliases}, but {} is absent. Build/sign/resolve the release workflow before target assembly",
            source.display(),
            workflow.display(),
        );
    }
    let target_package = package_target(target);
    let profile = frontend_profile(target);
    let mut selected = BTreeMap::<String, Vec<&axiom_ui::UiExtensionImport>>::new();
    for import in &ir.extension_imports {
        selected
            .entry(import.alias.clone())
            .or_default()
            .push(import);
    }
    let mut runtime_entries = Vec::new();
    let mut files = BTreeMap::new();
    let mut lock_entries = Vec::new();
    for (alias, imports) in selected {
        // AxiomDeps.toml is the only source registry. Rebuild/reuse its
        // content-addressed development cache first, then require it to match
        // the signed release workflow exactly. This gives `axiom run` a normal
        // source-edit loop without allowing an unsigned cache artifact to
        // cross the target boundary.
        let source_build = build_source_extension(&SourceBuildOptions {
            deps: root.join("AxiomDeps.toml"),
            alias: alias.clone(),
            output_root: PathBuf::from(".axiom/extensions"),
            target: target_package,
            clean: false,
        })
        .with_context(|| {
            format!("AXIOM_EXTENSION_SOURCE_BUILD: build or reuse registered source for `{alias}`")
        })?;
        let loaded = load_verified_extension_target(&workflow, &alias, target_package)
            .with_context(|| {
                format!(
                    "AXIOM_EXTENSION_ASSEMBLY: resolve `{alias}` for {}",
                    target.as_str()
                )
            })?;
        if source_build.module_sha256 != loaded.report.provenance.module_sha256 {
            bail!(
                "AXIOM_EXTENSION_SOURCE_RELEASE_MISMATCH: `{alias}` source builds to {}, but the signed release workflow selects {}. Sign/resolve a release for the current source; the unsigned development cache is never embedded",
                source_build.module_sha256,
                loaded.report.provenance.module_sha256,
            );
        }
        let effective_authority = axiom_lib::extension_authority::EffectiveTargetAuthority {
            permissions: loaded.effective.permissions.clone(),
            budgets: loaded.effective.budgets,
        };
        profile
            .validate_authority(&effective_authority)
            .with_context(|| {
                format!(
                    "AXIOM_EXTENSION_PROFILE: `{alias}` is not permitted in the {} frontend host",
                    target.as_str()
                )
            })?;
        for import in &imports {
            if import.interface_sha256 != loaded.report.provenance.interface_sha256 {
                bail!(
                    "AXIOM_EXTENSION_INTERFACE_MISMATCH: `{alias}` source binding {} does not match the signed package interface",
                    import.local_name
                );
            }
        }
        let exports = imports
            .iter()
            .map(|import| import.export.clone())
            .collect::<BTreeSet<_>>()
            .into_iter()
            .collect::<Vec<_>>();
        let mut bindings = Vec::new();
        let mut seen_bindings = BTreeSet::new();
        for (action_id, step) in axiom_ui::reactive_program::extension_bindings(ir) {
            let axiom_ui::UiActionStep::ExtensionInvoke {
                alias: step_alias,
                export,
                interface_sha256,
                abi_symbol,
                state_scope,
                ..
            } = step
            else {
                continue;
            };
            if step_alias != &alias {
                continue;
            }
            if !exports.contains(export)
                || interface_sha256 != &loaded.report.provenance.interface_sha256
            {
                bail!("AXIOM_EXTENSION_BINDING_MISMATCH: `{alias}` action binding disagrees with its verified export interface");
            }
            if !seen_bindings.insert((action_id.to_string(), export.clone(), state_scope.clone())) {
                continue;
            }
            bindings.push(serde_json::json!({
                "actionSemanticId": action_id,
                "export": export,
                "interfaceSha256": interface_sha256,
                "abiSymbol": abi_symbol,
                "stateScope": state_scope,
            }));
        }
        bindings.sort_by(|left, right| {
            left["actionSemanticId"]
                .as_str()
                .cmp(&right["actionSemanticId"].as_str())
        });
        let module_sha256 = loaded.report.provenance.module_sha256.clone();
        let package_sha256 = sha256_bytes(&loaded.package_bytes);
        let authority_sha256 = sha256_bytes(&loaded.authority_lock_bytes);
        let package_lock_sha256 = sha256_bytes(&loaded.package_lock_bytes);
        let module_path = format!("runtime/extensions/modules/{module_sha256}/module.wasm");
        let package_path = format!("runtime/extensions/packages/{package_sha256}.axiom");
        let authority_path = format!("runtime/extensions/authority/{authority_sha256}.json");
        let package_lock_path = format!("runtime/extensions/locks/{package_lock_sha256}.json");
        for (path, bytes) in [
            (module_path.clone(), loaded.module_bytes),
            (package_path.clone(), loaded.package_bytes),
            (authority_path.clone(), loaded.authority_lock_bytes),
            (package_lock_path.clone(), loaded.package_lock_bytes),
        ] {
            match files.get(&path) {
                Some(existing) if existing == &bytes => {}
                Some(_) => bail!("AXIOM_EXTENSION_ASSEMBLY: conflicting content-addressed extension artifact `{path}`"),
                None => {
                    files.insert(path, bytes);
                }
            }
        }
        let entry = serde_json::json!({
            "extension": alias,
            "application": loaded.application,
            "exports": exports,
            "interfaceSha256": loaded.report.provenance.interface_sha256,
            "target": target.as_str(),
            "verified": true,
            "moduleSha256": module_sha256,
            "packageSha256": package_sha256,
            "authoritySha256": authority_sha256,
            "packageLockSha256": package_lock_sha256,
            "packageSignerSha256": loaded.report.provenance.package_signer_sha256,
            "limitsSha256": loaded.report.provenance.limits_sha256,
            "modulePath": module_path,
            "packagePath": package_path,
            "authorityLockPath": authority_path,
            "packageLockPath": package_lock_path,
            "effectiveAuthority": loaded.effective,
            "bindings": bindings,
            "runtime": {
                "engine": loaded.report.provenance.engine,
                "broker": loaded.report.provenance.broker,
                "host": loaded.report.provenance.host,
            },
        });
        lock_entries.push(entry.clone());
        runtime_entries.push(entry);
    }
    Ok(VerifiedExtensionAssembly {
        runtime_entries,
        files,
        lock: serde_json::json!({
            "format": "axiom-application-extension-lock/v1",
            "target": target.as_str(),
            "extensions": lock_entries,
        }),
    })
}

fn build_application_runtime_config_value(
    compilation: &UiCompilation,
    lock_path: &Path,
    assembly: &VerifiedExtensionAssembly,
) -> Result<serde_json::Value> {
    let mut config = build_verified_runtime_config_value(compilation, lock_path)?;
    config["extensions"] = serde_json::Value::Array(assembly.runtime_entries.clone());
    Ok(config)
}

/// Attach the local Inspector only to an interactive development build. The
/// connection file is session-scoped, loopback-only, and never consulted by
/// release assembly, so picker/capture code cannot enter production output by
/// accident.
fn development_runtime_config_value(
    source: &Path,
    compilation: &UiCompilation,
    lock_path: &Path,
    assembly: &VerifiedExtensionAssembly,
    target: UiTarget,
) -> Result<serde_json::Value> {
    let mut config = build_application_runtime_config_value(compilation, lock_path, assembly)?;
    if target == UiTarget::Web {
        use ed25519_dalek::Signer;
        static KEY: std::sync::OnceLock<[u8; 32]> = std::sync::OnceLock::new();
        let seed = match KEY.get() {
            Some(seed) => *seed,
            None => {
                let seed = axiom_database::developer::ephemeral_signing_seed()?;
                let _ = KEY.set(seed);
                *KEY.get().unwrap()
            }
        };
        let key = ed25519_dalek::SigningKey::from_bytes(&seed);
        for contract in config["contracts"].as_array_mut().into_iter().flatten() {
            if contract["verified"] == false {
                let bytes = BASE64.decode(
                    contract["artifactBase64"]
                        .as_str()
                        .context("local development artifact bytes unavailable")?,
                )?;
                contract["signature"] = BASE64
                    .encode(key.sign(&Sha256::digest(&bytes)).to_bytes())
                    .into();
                contract["publicKey"] = BASE64.encode(key.verifying_key().to_bytes()).into();
                contract["signatureAuthority"] = "local-development".into();
                // Keep verified=false. This authenticates local bytes for
                // the decoder without claiming published release authority.
            }
        }
    }
    let mut directory = source
        .parent()
        .filter(|value| !value.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    loop {
        // w3-d2: the one connection check (no symlink, owner-only file,
        // strictly loopback endpoint); the endpoint embedded is rebuilt from
        // the parsed loopback address.
        if let Some(connection) =
            axiom_lib::live_inspection::find_project_connection(directory)?
        {
            let endpoint = connection.loopback_endpoint()?.origin();
            config["inspector"] = serde_json::json!({
                "format": "axiom-inspector-target/v1",
                "enabled": true,
                "endpoint": endpoint,
                "token": connection.token,
                "graphRevision": connection.graph_revision,
                "target": target.as_str(),
                "host": "axiom-ui-host",
                "hostVersion": env!("CARGO_PKG_VERSION"),
            });
            break;
        }
        let Some(parent) = directory.parent() else {
            break;
        };
        if parent == directory {
            break;
        }
        directory = parent;
    }
    Ok(config)
}

#[allow(dead_code)] // no caller today; removing it is out of scope for a lint-only pass
fn build_verified_runtime_config(compilation: &UiCompilation, lock_path: &Path) -> Result<String> {
    runtime_config_source(&build_verified_runtime_config_value(
        compilation,
        lock_path,
    )?)
}

fn runtime_config_source(runtime_config: &serde_json::Value) -> Result<String> {
    Ok(format!(
        "// Compiler-owned opaque runtime configuration. Never materialized in the workspace.\nexport const runtimeConfig = {} as const;\n",
        serde_json::to_string(runtime_config)?
    ))
}

fn locked_ui_input(root: &Path, relative: &Path, kind: &str) -> Result<PathBuf> {
    if relative.is_absolute()
        || !relative
            .components()
            .all(|part| matches!(part, Component::Normal(_)))
    {
        bail!(
            "AXIOM_UI_RUNTIME_LOCK: {} path must be a safe lock-relative path",
            kind
        )
    }
    let path = root.join(relative);
    axiom_lib::compiler_sandbox::check_source_path(root, &path)?;
    Ok(path)
}

fn sha256_bytes(value: &[u8]) -> String {
    format!("{:x}", Sha256::digest(value))
}

fn materialize_runtime_facade_package(project: &Path) -> Result<()> {
    let destination = project.join("virtual/axiom-runtime");
    std::fs::create_dir_all(&destination)?;
    // These files are part of the CLI protocol, not application source. Embed
    // them in the executable so a released CLI never depends on the absolute
    // CARGO_MANIFEST_DIR of the machine that compiled it or on a monorepo
    // checkout being present on the developer's machine.
    for (name, contents) in [
        (
            "index.js",
            include_bytes!("../../../../acore-diff/packages/axiom-lynx-runtime/src/index.js")
                .as_slice(),
        ),
        (
            "lynx-adapter.js",
            include_bytes!(
                "../../../../acore-diff/packages/axiom-lynx-runtime/src/lynx-adapter.js"
            )
            .as_slice(),
        ),
    ] {
        std::fs::write(destination.join(name), contents)?;
    }
    Ok(())
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct OpaqueUiAsset {
    #[serde(default)]
    embedded: Option<axiom_lib::component_library::Resource>,
    path: String,
    sha256: String,
}

/// Embed compiler-declared, content-addressed assets into the private TSX
/// input as data URLs. Native delivery currently transports one Lynx bundle,
/// so a sibling asset file would never reach either host. A changed file is
/// rejected until the Acore graph has been recompiled with its new digest.
fn embed_declared_assets(
    build: &VirtualReactLynxBuild,
    asset_root: &Path,
    project: &Path,
) -> Result<()> {
    let manifest = build
        .files
        .get("virtual/axiom-assets.json")
        .ok_or_else(|| {
            anyhow::anyhow!("AXIOM_UI_ASSET_MANIFEST: virtual asset manifest is missing")
        })?;
    let assets: Vec<OpaqueUiAsset> = serde_json::from_str(&manifest.content)
        .context("AXIOM_UI_ASSET_MANIFEST: parse compiler-owned asset manifest")?;
    for asset in assets {
        let relative = Path::new(&asset.path);
        if relative.is_absolute()
            || !relative
                .components()
                .all(|part| matches!(part, Component::Normal(_)))
            || !matches!(
                relative.extension().and_then(|value| value.to_str()),
                Some("png" | "jpg" | "jpeg" | "webp" | "svg" | "ttf" | "otf")
            )
        {
            bail!(
                "AXIOM_UI_ASSET_PATH: asset path must be a safe relative image path: {}",
                asset.path
            );
        }
        if asset.sha256.len() != 64 || !asset.sha256.bytes().all(|byte| byte.is_ascii_hexdigit()) {
            bail!(
                "AXIOM_UI_ASSET_MANIFEST: asset digest is invalid for {}",
                asset.path
            );
        }
        let bytes = if let Some(resource) = &asset.embedded {
            if resource.path != asset.path || resource.sha256 != asset.sha256 {
                bail!("AXIOM_UI_ASSET_MANIFEST: embedded descriptor differs");
            }
            let bytes = resource.bytes()?;
            let (media, kind) =
                axiom_ui::style_resources::validate(&asset.path, &bytes, UiTarget::Web)?;
            if resource.kind != kind || resource.media_type != media {
                bail!("AXIOM_UI_ASSET_MANIFEST: resource media differs");
            }
            bytes
        } else {
            std::fs::read(asset_root.join(relative))?
        };
        if sha256_bytes(&bytes) != asset.sha256 {
            bail!("AXIOM_UI_ASSET_CHANGED: declared asset {} changed after Acore compilation; save/recompile before native delivery", asset.path);
        }
        let mime = match relative.extension().and_then(|value| value.to_str()) {
            Some("png") => "image/png",
            Some("jpg" | "jpeg") => "image/jpeg",
            Some("webp") => "image/webp",
            Some("svg") => "image/svg+xml",
            Some("ttf") => "font/ttf",
            Some("otf") => "font/otf",
            _ => unreachable!("asset extension was validated above"),
        };
        let encoded = BASE64.encode(&bytes);
        let escaped_path = asset.path.replace('&', "&amp;").replace('"', "&quot;");
        let mut replacements = 0usize;
        for attribute in ["src", "placeholder"] {
            let reference = format!("{attribute}=\"./assets/{escaped_path}\"");
            let embedded = if mime == "image/svg+xml" && attribute == "src" {
                let content = std::str::from_utf8(&bytes)
                    .context("AXIOM_UI_ASSET_EMBED: declared SVG is not UTF-8")?;
                format!("content={{{}}}", serde_json::to_string(content)?)
            } else {
                format!("{attribute}=\"data:{mime};base64,{encoded}\"")
            };
            for file in build
                .files
                .values()
                .filter(|file| file.path.ends_with(".tsx"))
            {
                let generated = project.join(&file.path);
                let source = std::fs::read_to_string(&generated).with_context(|| {
                    format!("AXIOM_UI_ASSET_EMBED: read {}", generated.display())
                })?;
                let count = source.matches(&reference).count();
                if count > 0 {
                    std::fs::write(&generated, source.replace(&reference, &embedded))
                        .with_context(|| {
                            format!("AXIOM_UI_ASSET_EMBED: write {}", generated.display())
                        })?;
                    replacements += count;
                }
            }
        }
        let reference = format!("url(\"./assets/{}\")", asset.path);
        let embedded = format!("url(\"data:{mime};base64,{encoded}\")");
        for file in build.files.values().filter(|f| f.path.ends_with(".css")) {
            let generated = project.join(&file.path);
            let source = std::fs::read_to_string(&generated)?;
            let count = source.matches(&reference).count();
            if count > 0 {
                std::fs::write(&generated, source.replace(&reference, &embedded))?;
                replacements += count;
            }
        }
        if replacements == 0 {
            bail!(
                "AXIOM_UI_ASSET_REFERENCE: declared asset {} has no generated image reference",
                asset.path
            );
        }
    }
    Ok(())
}

/// Materialize compiler-owned virtual files only under a private cache. This
/// exists because Rspeedy is a filesystem compiler; no caller-supplied path is
/// used and no generated source enters the Acore workspace or release input.
fn compile_virtual_lynx_bundle(
    build: &VirtualReactLynxBuild,
    runtime_config: &str,
    asset_root: &Path,
    target: UiTarget,
    has_component_contracts: bool,
) -> Result<PathBuf> {
    if build
        .files
        .values()
        .any(|file| !file.read_only || !file.path.starts_with("virtual/"))
    {
        bail!(
            "AXIOM_UI_VIRTUAL_INPUT: native delivery accepts only read-only virtual compiler files"
        );
    }
    // A graph revision is shared by equivalent iOS and Android compilations.
    // Each watcher needs its own disposable Rspeedy workspace: deleting a
    // graph-global directory lets one target destroy the other target's build
    // midway through compilation.
    let project = ui_build_workspace(
        &ui_cache_root()?,
        &build.graph_revision,
        target,
        std::process::id(),
    );
    if project.exists() {
        std::fs::remove_dir_all(&project)
            .with_context(|| format!("cannot reset opaque UI build cache {}", project.display()))?;
    }
    if ui_debug_enabled() {
        eprintln!(
            "AXIOM_UI_BUILD: compiling {} graph {} in {}",
            target.as_str(),
            build.graph_revision,
            project.display()
        );
    }
    let virtual_root = project.join("virtual");
    std::fs::create_dir_all(&virtual_root)?;
    for file in build.files.values() {
        let relative = Path::new(&file.path);
        if relative.components().count() != 2 || relative.parent() != Some(Path::new("virtual")) {
            bail!("AXIOM_UI_VIRTUAL_INPUT: unsafe virtual path {}", file.path);
        }
        let destination = project.join(relative);
        let content = if file.path == "virtual/axiom-runtime-config.ts" {
            runtime_config
        } else {
            &file.content
        };
        std::fs::write(&destination, content).with_context(|| {
            format!("cannot write opaque virtual file {}", destination.display())
        })?;
    }
    if runtime_config.contains("\"inspector\"") {
        instrument_native_inspector(&project)?;
    }
    materialize_runtime_facade_package(&project)?;
    embed_declared_assets(build, asset_root, &project)?;
    if !project.join("virtual/main.tsx").is_file() {
        bail!("AXIOM_UI_LOWERING: virtual ReactLynx entrypoint is missing");
    }
    std::fs::write(
        project.join("package.json"),
        "{\"private\":true,\"type\":\"module\"}\n",
    )?;
    std::fs::write(project.join("tsconfig.json"), LYNX_TSCONFIG)?;
    std::fs::write(project.join("lynx.config.mjs"), LYNX_RSPEEDY_CONFIG)?;
    std::fs::write(
        project.join("acore-native-touch.mjs"),
        LYNX_NATIVE_TOUCH_PLUGIN,
    )?;
    let component_modules = ensure_lynx_ui_toolchain()?;
    link_compiler_dependencies(&component_modules, &project)?;

    let node = resolve_rspack_node()?;
    let rspeedy = component_modules.join("@lynx-js/rspeedy/bin/rspeedy.js");
    if !rspeedy.is_file() {
        bail!("AXIOM_UI_TOOLCHAIN: pinned ReactLynx compiler is incomplete at {}; retry provisioning the frozen frontend toolchain", component_modules.display());
    }
    // The frozen compiler runs without ambient user configuration. Rsbuild's
    // config discovery still needs a valid home, even with an empty env.
    let compiler_home = project.join("sandbox-home");
    std::fs::create_dir_all(&compiler_home)?;
    let output = axiom_lib::compiler_sandbox::command_with_staging(&node, asset_root, None)?
        .env("HOME", &compiler_home)
        .arg(&rspeedy)
        .arg("build")
        .arg("--config")
        .arg(project.join("lynx.config.mjs"))
        .current_dir(&project)
        // ReactLynx transitively invokes Browserslist. Its database-age notice
        // is unrelated to a native bundle and must not make an exact pinned,
        // opaque compiler cache nondeterministic or require developer-local
        // package mutation. Dependency upgrades happen only by updating the
        // reviewed toolchain pin.
        .env("BROWSERSLIST_IGNORE_OLD_DATA", "true")
        .env("NODE_DISABLE_COMPILE_CACHE", "1")
        // Never inherit ambient overrides. Checked contract IR selects UIKit
        // raw touches on iOS and View-based native accessibility on Android.
        .env(
            "AXIOM_UI_NATIVE_ACTION_TOUCH",
            if target == UiTarget::Ios && has_component_contracts {
                "true"
            } else {
                "false"
            },
        )
        .env(
            "AXIOM_UI_NATIVE_VIEW_ACCESSIBILITY",
            if target == UiTarget::Android && has_component_contracts {
                "true"
            } else {
                "false"
            },
        )
        .output()
        .with_context(|| {
            format!(
                "cannot start the pinned ReactLynx compiler at {}",
                node.display()
            )
        })?;
    if ui_debug_enabled() {
        let stdout = String::from_utf8_lossy(&output.stdout);
        let stderr = String::from_utf8_lossy(&output.stderr);
        if !stdout.trim().is_empty() {
            eprintln!("AXIOM_UI_COMPILER_STDOUT:\n{}", stdout.trim());
        }
        if !stderr.trim().is_empty() {
            eprintln!("AXIOM_UI_COMPILER_STDERR:\n{}", stderr.trim());
        }
    }
    require_success("ReactLynx bundle compilation", &output)?;
    let bundle = project.join("dist/main.lynx.bundle");
    if !bundle.is_file() || std::fs::metadata(&bundle)?.len() == 0 {
        bail!("AXIOM_UI_BUNDLE: the pinned compiler completed without dist/main.lynx.bundle");
    }
    Ok(bundle)
}

fn instrument_native_inspector(project: &Path) -> Result<()> {
    let runtime_path = project.join("virtual/axiom-ui-runtime.tsx");
    let mut runtime = std::fs::read_to_string(&runtime_path)?;
    runtime.push_str(NATIVE_INSPECTOR_DEVELOPMENT_SOURCE);
    std::fs::write(&runtime_path, runtime)?;

    let main_path = project.join("virtual/main.tsx");
    let main = std::fs::read_to_string(&main_path)?;
    let main = main.replace(
        "AxiomMotionRoot, AxiomNavigationProvider, AxiomViewportRoot, useAxiomNavigation",
        "AxiomInspectorRoot, AxiomMotionRoot, AxiomNavigationProvider, AxiomViewportRoot, useAxiomNavigation",
    );
    let main = main.replace(
        "root.render(<AxiomViewportRoot>",
        "root.render(<AxiomInspectorRoot><AxiomViewportRoot>",
    );
    let main = main.replace(
        "</AxiomViewportRoot>);",
        "</AxiomViewportRoot></AxiomInspectorRoot>);",
    );
    if !main.contains("AxiomInspectorRoot") {
        bail!("AXIOM_INSPECTOR_INSTRUMENTATION: native entrypoint shape is unsupported");
    }
    std::fs::write(&main_path, main)?;

    let css_path = project.join("virtual/axiom-ui.css");
    let mut css = std::fs::read_to_string(&css_path)?;
    css.push_str("\n.axiom-inspector-root{position:relative;min-height:100%;}.axiom-inspector-highlight{position:absolute;left:8px;right:8px;top:8px;z-index:2147483647;padding:6px 10px;border-width:2px;border-color:#c9ff68;background-color:#07100f;border-radius:8px;}.axiom-inspector-highlight-label{color:#c9ff68;font-size:11px;}\n");
    std::fs::write(&css_path, css)?;
    Ok(())
}

fn resolve_rspack_node() -> Result<PathBuf> {
    let candidates = std::env::var_os("AXIOM_UI_NODE")
        .map(PathBuf::from)
        .into_iter()
        .chain(std::iter::once(PathBuf::from("node")));
    for candidate in candidates {
        if candidate.is_absolute() && !candidate.is_file() {
            continue;
        }
        let Ok(output) = Command::new(&candidate).arg("--version").output() else {
            continue;
        };
        if output.status.success()
            && rspack_supports_node_version(String::from_utf8_lossy(&output.stdout).trim())
        {
            return Ok(candidate);
        }
    }
    bail!("AXIOM_UI_NODE_VERSION: ReactLynx compilation requires Node.js 20.19+ or 22.12+ on PATH")
}

fn rspack_supports_node_version(version: &str) -> bool {
    let mut parts = version
        .strip_prefix('v')
        .unwrap_or(version)
        .split('.')
        .filter_map(|part| part.parse::<u64>().ok());
    match (parts.next(), parts.next()) {
        (Some(20), Some(minor)) => minor >= 19,
        (Some(major), Some(minor)) if major >= 22 => major > 22 || minor >= 12,
        _ => false,
    }
}

fn ui_build_workspace(root: &Path, graph_revision: &str, target: UiTarget, pid: u32) -> PathBuf {
    root.join("builds")
        .join(graph_revision)
        .join(format!("{}-{pid}", target.as_str()))
}

fn ensure_lynx_ui_toolchain() -> Result<PathBuf> {
    let root = ui_cache_root()?
        .join("toolchain/frontend")
        .join(FRONTEND_TOOLCHAIN_ID.trim_start_matches("sha256:"))
        .join(format!(
            "{}-{}",
            std::env::consts::OS,
            std::env::consts::ARCH
        ));
    let modules = root.join("node_modules");
    let package = modules.join("@lynx-js/lynx-ui/package.json");
    if package.is_file() {
        verify_lynx_ui_toolchain(&root, &package).with_context(|| format!(
            "LYNX_PACKAGE_MISMATCH: frozen toolchain cache {} is incomplete or changed; remove that cache and retry", root.display()))?;
        return Ok(modules);
    }
    let parent = root.parent().expect("toolchain cache has a parent");
    std::fs::create_dir_all(parent)?;
    let nonce = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)?
        .as_nanos();
    let staging = parent.join(format!(".install-{}-{nonce}", std::process::id()));
    std::fs::create_dir(&staging)?;
    std::fs::write(staging.join("package.json"), FRONTEND_PACKAGE_JSON)?;
    std::fs::write(staging.join("package-lock.json"), FRONTEND_PACKAGE_LOCK)?;
    let output = Command::new("npm")
        .args([
            "ci",
            "--ignore-scripts",
            "--legacy-peer-deps",
            "--no-audit",
            "--no-fund",
        ])
        .current_dir(&staging)
        .output()
        .context("cannot provision the frozen frontend npm resolution")?;
    require_success("frozen frontend npm ci", &output)?;
    verify_lynx_ui_toolchain(
        &staging,
        &staging.join("node_modules/@lynx-js/lynx-ui/package.json"),
    )?;
    if std::fs::rename(&staging, &root).is_err() {
        // Another target may have completed the same install. Reuse only a
        // fully verified winner; npm ci never deletes another build's modules.
        verify_lynx_ui_toolchain(&root, &package)?;
        std::fs::remove_dir_all(&staging)?;
    }
    Ok(modules)
}

fn verify_lynx_ui_toolchain(root: &Path, _package: &Path) -> Result<()> {
    let lock_bytes = std::fs::read(root.join("package-lock.json"))?;
    if sha256_bytes(&lock_bytes) != FRONTEND_PACKAGE_LOCK_SHA256
        || std::fs::read(root.join("package.json"))? != FRONTEND_PACKAGE_JSON.as_bytes()
    {
        bail!("LYNX_PACKAGE_MISMATCH: complete npm resolution/package metadata differs from the embedded frontend toolchain");
    }
    let lock: serde_json::Value = serde_json::from_slice(&lock_bytes)?;
    for &(name, version, integrity) in FRONTEND_PACKAGES {
        let locked = &lock["packages"][format!("node_modules/{name}")];
        let installed: serde_json::Value = serde_json::from_slice(&std::fs::read(
            root.join("node_modules").join(name).join("package.json"),
        )?)?;
        if installed["version"].as_str() != Some(version)
            || locked["version"].as_str() != Some(version)
            || locked["integrity"].as_str() != Some(integrity)
        {
            bail!("LYNX_PACKAGE_MISMATCH: {name} must match exact version {version} and the frozen npm integrity");
        }
    }
    Ok(())
}

#[cfg(unix)]
fn link_compiler_dependencies(components: &Path, project: &Path) -> Result<()> {
    let destination = project.join("node_modules");
    std::fs::create_dir_all(&destination)?;
    // Every module comes from the complete frozen resolution; an engine demo
    // cannot supply an unrecorded transitive dependency.
    for source in [components] {
        for entry in std::fs::read_dir(source)? {
            let entry = entry?;
            let name = entry.file_name();
            if name.to_string_lossy().starts_with('@') && entry.path().is_dir() {
                let scope = destination.join(&name);
                std::fs::create_dir_all(&scope)?;
                for package in std::fs::read_dir(entry.path())? {
                    let package = package?;
                    let target = scope.join(package.file_name());
                    if !target.exists() {
                        std::os::unix::fs::symlink(package.path(), target)?;
                    }
                }
            } else {
                let target = destination.join(&name);
                if !target.exists() {
                    std::os::unix::fs::symlink(entry.path(), target)?;
                }
            }
        }
    }
    Ok(())
}

#[cfg(not(unix))]
fn link_compiler_dependencies(_components: &Path, _project: &Path) -> Result<()> {
    bail!("AXIOM_UI_PLATFORM: native UI bundle compilation currently requires a Unix host")
}

fn deliver_ios_simulator_bundle(
    host: &UiHostInstallation,
    bundle: &Path,
    event: &HotReloadEvent,
    initial_delivery: bool,
    runtime_config_fingerprint: &str,
    extension_files: &BTreeMap<String, Vec<u8>>,
) -> Result<IosDeliveryAcknowledgement> {
    check_installed_frontend(host, UiTarget::Ios)?;
    let artifact = host.artifact.as_ref().ok_or_else(|| {
        anyhow::anyhow!("native iOS delivery requires an installed signed UI Host release")
    })?;
    let preparation_progress =
        ui_host_spinner(format!("Preparing iOS UI Host {}...", artifact.version));
    let app = extract_ios_host_application(&host.host_root.join(&artifact.file), &artifact.version);
    preparation_progress.finish_and_clear();
    let app = app?;
    let device = select_ios_simulator()?;
    if initial_delivery {
        let boot_progress = ui_host_spinner("Preparing the iOS Simulator...");
        let boot = (|| {
            let _ = Command::new("xcrun")
                .args(["simctl", "boot", &device])
                .output()?;
            require_success(
                "iOS Simulator boot",
                &Command::new("xcrun")
                    .args(["simctl", "bootstatus", &device, "-b"])
                    .output()?,
            )?;
            // `simctl` can boot and launch a device without making Simulator.app
            // visible. Development mode must show the running native application.
            require_success(
                "iOS Simulator window",
                &Command::new("open").args(["-a", "Simulator"]).output()?,
            )
        })();
        boot_progress.finish_and_clear();
        boot?;
    }
    let existing_container = ios_host_data_container(&device)?;
    let expected_executable = sha256_file(&app.join("AxiomUIHost"))?;
    let installed_executable_matches =
        ios_host_container(&device, "app")?.is_some_and(|container| {
            sha256_file(&PathBuf::from(container.trim()).join("AxiomUIHost"))
                .ok()
                .as_deref()
                == Some(expected_executable.as_str())
        });
    let installed_artifact_matches = installed_executable_matches
        && existing_container.as_ref().is_some_and(|container| {
            let marker = PathBuf::from(container.trim())
                .join("Library/Application Support/AxiomUIHost")
                .join(HOST_ARTIFACT_MARKER);
            std::fs::read_to_string(marker)
                .ok()
                .is_some_and(|value| value.trim() == artifact.sha256)
        });
    let installed_now = existing_container.is_none() || !installed_artifact_matches;
    let container = if installed_now {
        let install_progress = ui_host_spinner(format!(
            "Installing Axiom UI Host {} on the iOS Simulator...",
            artifact.version
        ));
        // The bundle identifier is stable across host releases. Replace an
        // older installed app when its artifact marker is absent or differs;
        // otherwise a newly verified archive can be paired with a stale host
        // binary that still speaks an older delivery protocol.
        let installation = (|| {
            let _ = Command::new("xcrun")
                .args(["simctl", "terminate", &device, IOS_HOST_BUNDLE_ID])
                .output()?;
            require_success(
                "Axiom UI Host install",
                &Command::new("xcrun")
                    .args(["simctl", "install", &device, app.to_string_lossy().as_ref()])
                    .output()?,
            )?;
            ios_host_data_container(&device)?.ok_or_else(|| {
                anyhow::anyhow!(
                    "Axiom UI Host was installed but its Simulator container is unavailable"
                )
            })
        })();
        install_progress.finish_and_clear();
        installation?
    } else {
        existing_container.expect("matching artifact has an installed data container")
    };
    let support = PathBuf::from(container.trim()).join("Library/Application Support/AxiomUIHost");
    std::fs::create_dir_all(&support)?;
    if installed_now {
        std::fs::write(
            support.join(HOST_ARTIFACT_MARKER),
            format!("{}\n", artifact.sha256),
        )?;
    }
    let prior_runtime_config =
        std::fs::read_to_string(support.join(NATIVE_RUNTIME_CONFIG_MARKER)).ok();
    let restart_required = native_runtime_restart_required(
        initial_delivery,
        installed_now,
        prior_runtime_config.as_deref().map(str::trim),
        runtime_config_fingerprint,
    );
    // The native runtime deliberately refuses to replace verified contracts in
    // a live process. Stop it before staging a changed revision so the old host
    // cannot acknowledge the new files with its stale runtime configuration.
    if restart_required && !installed_now {
        let _ = Command::new("xcrun")
            .args(["simctl", "terminate", &device, IOS_HOST_BUNDLE_ID])
            .output()?;
    }
    let (delivery_mode, fallback_reason) = native_delivery_plan(event, restart_required);
    let base_graph_revision = previous_ios_graph_revision(&support);
    // UiDevelopmentSession sequence numbers restart with every CLI process.
    // The host, however, is long-lived and uses the sequence/graph pair to
    // decide whether a template must reload. Allocate a delivery sequence from
    // host-owned state so a fresh `axiom run` cannot falsely accept an earlier
    // acknowledgement for the same graph revision.
    let delivery_sequence = next_ios_delivery_sequence(&support, event.sequence);
    let _ = std::fs::remove_file(support.join("axiom.app.diagnostic.json"));
    stage_extension_files(&support, extension_files)?;
    atomic_copy(bundle, &support.join("axiom.app.lynx.bundle"))?;
    atomic_json(
        &support.join("axiom.app.revision.json"),
        &serde_json::json!({
            "format": "axiom-ui-host-revision/v2", "sequence": delivery_sequence, "graphRevision": event.graph_revision,
            "bundleSha256": sha256_file(bundle)?,
            "deliveryMode": delivery_mode.as_protocol_value(),
            "baseGraphRevision": base_graph_revision,
            "fallbackReason": fallback_reason,
        }),
    )?;
    if restart_required {
        require_success(
            "Axiom UI Host launch",
            &Command::new("xcrun")
                .args(["simctl", "launch", &device, IOS_HOST_BUNDLE_ID])
                .output()?,
        )?;
    }
    let acknowledgement =
        wait_for_ios_acknowledgement(&support, delivery_sequence, &event.graph_revision)?;
    std::fs::write(
        support.join(NATIVE_APPLIED_GRAPH_MARKER),
        format!("{}\n", event.graph_revision),
    )?;
    std::fs::write(
        support.join(NATIVE_RUNTIME_CONFIG_MARKER),
        format!("{runtime_config_fingerprint}\n"),
    )?;
    Ok(acknowledgement)
}

fn native_runtime_restart_required(
    initial_delivery: bool,
    installed_now: bool,
    previous_fingerprint: Option<&str>,
    next_fingerprint: &str,
) -> bool {
    initial_delivery || installed_now || previous_fingerprint != Some(next_fingerprint)
}

/// Android mirrors the iOS fixed-file protocol, but transport goes through
/// `adb run-as` so bundle/revision/ack records remain app-private. The shipped
/// Android artifact is intentionally a debuggable development host; a future
/// product APK must not inherit this transport capability.
fn deliver_android_emulator_bundle(
    host: &UiHostInstallation,
    bundle: &Path,
    event: &HotReloadEvent,
    initial_delivery: bool,
    runtime_config_fingerprint: &str,
    loopback_base_urls: &[String],
    extension_files: &BTreeMap<String, Vec<u8>>,
) -> Result<IosDeliveryAcknowledgement> {
    check_installed_frontend(host, UiTarget::Android)?;
    let artifact = host.artifact.as_ref().ok_or_else(|| {
        anyhow::anyhow!("native Android delivery requires an installed signed UI Host release")
    })?;
    let apk = host.host_root.join(&artifact.file);
    if !apk.is_file() {
        bail!(
            "installed Android UI Host APK is missing: {}",
            apk.display()
        );
    }
    let device = select_android_emulator()?;
    configure_android_loopback(&device, loopback_base_urls)?;
    let installed = android_host_installed(&device)?;
    let installed_artifact_matches = installed
        && android_private_text(&device, HOST_ARTIFACT_MARKER)
            .is_some_and(|value| value.trim() == artifact.sha256);
    let installed_now = !installed || !installed_artifact_matches;
    if installed_now {
        let install_progress = ui_host_spinner(format!(
            "Installing Axiom UI Host {} on the Android Emulator...",
            artifact.version
        ));
        let installation = install_android_host(&device, &apk);
        install_progress.finish_and_clear();
        installation?;
    }
    android_run_as(&device, "mkdir -p files/axiom-ui-host")?;
    let support = android_delivery_cache(&device)?;
    let _ = android_run_as(
        &device,
        "rm -f files/axiom-ui-host/axiom.app.diagnostic.json",
    );
    if installed_now {
        let marker = support.join(HOST_ARTIFACT_MARKER);
        std::fs::write(&marker, format!("{}\n", artifact.sha256))?;
        android_push_private_file(&device, &marker, HOST_ARTIFACT_MARKER)?;
    }
    let prior_runtime_config = android_private_text(&device, NATIVE_RUNTIME_CONFIG_MARKER);
    let restart_required = native_runtime_restart_required(
        initial_delivery,
        installed_now,
        prior_runtime_config.as_deref().map(str::trim),
        runtime_config_fingerprint,
    );
    // Like iOS, Android's verified bridge refuses to replace contract inputs
    // inside a live process. Stop it before staging the next revision so a
    // stale Java/native runtime cannot acknowledge the new template first.
    if restart_required && !installed_now {
        require_success(
            "Axiom UI Host Android Emulator stop",
            &adb_command(
                &device,
                ["shell", "am", "force-stop", ANDROID_HOST_BUNDLE_ID],
            )
            .output()?,
        )?;
    }
    let (delivery_mode, fallback_reason) = native_delivery_plan(event, restart_required);
    let base_graph_revision = previous_android_graph_revision(&device);
    let delivery_sequence = next_android_delivery_sequence(&device, event.sequence);
    let revision = serde_json::json!({
        "format": "axiom-ui-host-revision/v2", "sequence": delivery_sequence,
        "graphRevision": event.graph_revision, "bundleSha256": sha256_file(bundle)?,
        "deliveryMode": delivery_mode.as_protocol_value(), "baseGraphRevision": base_graph_revision,
        "fallbackReason": fallback_reason,
    });
    let local_bundle = support.join("axiom.app.lynx.bundle");
    let local_revision = support.join("axiom.app.revision.json");
    stage_extension_files(&support, extension_files)?;
    atomic_copy(bundle, &local_bundle)?;
    atomic_json(&local_revision, &revision)?;
    android_push_private_file(&device, &local_bundle, "axiom.app.lynx.bundle")?;
    android_push_private_file(&device, &local_revision, "axiom.app.revision.json")?;
    android_push_private_extension_files(&device, &support, extension_files)?;
    if restart_required {
        require_success(
            "Axiom UI Host Android Emulator launch",
            &adb_command(
                &device,
                [
                    "shell",
                    "am",
                    "start",
                    "-n",
                    ANDROID_HOST_ACTIVITY_COMPONENT,
                ],
            )
            .output()?,
        )?;
    }
    let acknowledgement =
        wait_for_android_acknowledgement(&device, delivery_sequence, &event.graph_revision)?;
    let applied_graph = support.join(NATIVE_APPLIED_GRAPH_MARKER);
    std::fs::write(&applied_graph, format!("{}\n", event.graph_revision))?;
    android_push_private_file(&device, &applied_graph, NATIVE_APPLIED_GRAPH_MARKER)?;
    let marker = support.join(NATIVE_RUNTIME_CONFIG_MARKER);
    std::fs::write(&marker, format!("{runtime_config_fingerprint}\n"))?;
    android_push_private_file(&device, &marker, NATIVE_RUNTIME_CONFIG_MARKER)?;
    Ok(acknowledgement)
}

/// Development host builds can be signed with a fresh local key. Android
/// correctly refuses an in-place update when that key changes. This host uses
/// a fixed Axiom-owned development package ID, so it is safe to remove only
/// that package and retry; no user application package is touched.
fn install_android_host(device: &str, apk: &Path) -> Result<()> {
    let output = adb_command(device, ["install", "-r", apk.to_string_lossy().as_ref()]).output()?;
    if output.status.success() {
        return Ok(());
    }
    let diagnostic = format!(
        "{}\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    if !android_signature_conflict(&diagnostic) {
        return require_success("Axiom UI Host Android Emulator install", &output);
    }
    println!(
        "Replacing the stale Axiom development UI Host on the Android Emulator because its signing identity changed."
    );
    require_success(
        "Axiom UI Host Android Emulator stale-host removal",
        &adb_command(device, ["uninstall", ANDROID_HOST_BUNDLE_ID]).output()?,
    )?;
    require_success(
        "Axiom UI Host Android Emulator reinstall",
        &adb_command(device, ["install", apk.to_string_lossy().as_ref()]).output()?,
    )
}

fn android_signature_conflict(output: &str) -> bool {
    output.contains("INSTALL_FAILED_UPDATE_INCOMPATIBLE")
        || output.contains("signatures do not match")
}

/// Keep localhost contract URLs target-neutral. On Android, adb reverse makes
/// device loopback reach the developer machine just as Simulator loopback does.
/// Derive these URLs from the already verified runtime configuration so an app
/// without contract imports never needs a UI lock merely to launch.
fn android_loopback_base_urls(runtime_config: &serde_json::Value) -> Vec<String> {
    let mut urls = runtime_config["contracts"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|contract| contract["baseUrl"].as_str().map(str::to_string))
        .collect::<Vec<_>>();
    if let Some(endpoint) = runtime_config["inspector"]["endpoint"].as_str() {
        urls.push(endpoint.to_string());
    }
    urls
}

fn configure_android_loopback(device: &str, base_urls: &[String]) -> Result<()> {
    let mut ports = base_urls
        .iter()
        .filter_map(|base_url| loopback_port(base_url))
        .collect::<Vec<_>>();
    ports.sort_unstable();
    ports.dedup();
    for port in ports {
        let socket = format!("tcp:{port}");
        require_success(
            "Android local contract port forwarding",
            &adb_command(device, ["reverse", &socket, &socket]).output()?,
        )?;
    }
    Ok(())
}

fn loopback_port(base_url: &str) -> Option<u16> {
    let (default_port, authority) = if let Some(value) = base_url.strip_prefix("http://") {
        (80, value)
    } else {
        let value = base_url.strip_prefix("https://")?;
        (443, value)
    };
    let authority = authority.split('/').next()?;
    let (host, port) = authority
        .rsplit_once(':')
        .map(|(host, port)| (host, port.parse().ok()))
        .unwrap_or((authority, Some(default_port)));
    if matches!(host, "127.0.0.1" | "localhost" | "[::1]") {
        port
    } else {
        None
    }
}

fn adb_command<'a>(device: &'a str, args: impl IntoIterator<Item = &'a str>) -> Command {
    let mut command = Command::new("adb");
    command.args(["-s", device]);
    command.args(args);
    command
}

fn select_android_emulator() -> Result<String> {
    let requested = std::env::var("AXIOM_UI_ANDROID_DEVICE_SERIAL").ok();
    let output = command_stdout(
        "Android device discovery",
        Command::new("adb").arg("devices"),
    )?;
    let mut devices = output
        .lines()
        .skip(1)
        .filter_map(|line| {
            let mut fields = line.split_whitespace();
            let serial = fields.next()?;
            let state = fields.next()?;
            (state == "device").then(|| serial.to_string())
        })
        .collect::<Vec<_>>();
    if let Some(serial) = requested {
        if devices.iter().any(|candidate| candidate == &serial) {
            return Ok(serial);
        }
        bail!("AXIOM_UI_ANDROID_DEVICE: AXIOM_UI_ANDROID_DEVICE_SERIAL `{serial}` is not an authorized adb device");
    }
    devices.sort();
    devices.into_iter().find(|serial| serial.starts_with("emulator-"))
        .ok_or_else(|| anyhow::anyhow!("AXIOM_UI_ANDROID_EMULATOR_MISSING: start an Android Emulator (or set AXIOM_UI_ANDROID_DEVICE_SERIAL to an authorized development device), then rerun `axiom run`"))
}

fn android_host_installed(device: &str) -> Result<bool> {
    Ok(
        adb_command(device, ["shell", "pm", "path", ANDROID_HOST_BUNDLE_ID])
            .output()?
            .status
            .success(),
    )
}

fn android_delivery_cache(device: &str) -> Result<PathBuf> {
    let safe = device
        .chars()
        .map(|value| {
            if value.is_ascii_alphanumeric() {
                value
            } else {
                '_'
            }
        })
        .collect::<String>();
    let root = ui_cache_root()?.join("android-delivery").join(safe);
    std::fs::create_dir_all(&root)?;
    Ok(root)
}

fn android_run_as(device: &str, script: &str) -> Result<String> {
    // `adb shell` joins its local argv into one remote command line. Without
    // explicit quoting, `sh -c mkdir -p ...` gives `sh` only `mkdir` as the
    // script and treats the remaining words as positional parameters.
    let quoted_script = quote_remote_shell_argument(script);
    command_stdout(
        "Android UI Host private storage access",
        &mut adb_command(
            device,
            [
                "shell",
                "run-as",
                ANDROID_HOST_BUNDLE_ID,
                "sh",
                "-c",
                quoted_script.as_str(),
            ],
        ),
    )
}

fn quote_remote_shell_argument(value: &str) -> String {
    format!("'{}'", value.replace('\'', "'\"'\"'"))
}

fn android_push_private_file(device: &str, source: &Path, name: &str) -> Result<()> {
    let remote = format!("/data/local/tmp/axiom-ui-host-{name}");
    require_success(
        "Axiom UI Host Android bundle transfer",
        &adb_command(device, ["push", source.to_string_lossy().as_ref(), &remote]).output()?,
    )?;
    let copy = format!("cp {remote} files/axiom-ui-host/{name}");
    android_run_as(device, &copy)?;
    require_success(
        "Axiom UI Host Android temporary-file cleanup",
        &adb_command(device, ["shell", "rm", "-f", &remote]).output()?,
    )?;
    Ok(())
}

fn android_push_private_extension_files(
    device: &str,
    root: &Path,
    files: &BTreeMap<String, Vec<u8>>,
) -> Result<()> {
    for (relative, bytes) in files {
        validate_extension_artifact_path(relative)?;
        let source = root.join(relative);
        if !source.is_file() || sha256_file(&source)? != sha256_bytes(bytes) {
            bail!("AXIOM_UI_EXTENSION_DELIVERY: staged artifact `{relative}` changed before Android delivery");
        }
        let parent = Path::new(relative)
            .parent()
            .expect("validated extension artifact has a parent");
        let remote_name = format!("axiom-ui-extension-{}", sha256_bytes(bytes));
        let remote = format!("/data/local/tmp/{remote_name}");
        require_success(
            "Axiom UI Host Android extension transfer",
            &adb_command(device, ["push", source.to_string_lossy().as_ref(), &remote]).output()?,
        )?;
        android_run_as(
            device,
            &format!("mkdir -p files/axiom-ui-host/{}", parent.display()),
        )?;
        android_run_as(
            device,
            &format!("cp {remote} files/axiom-ui-host/{relative}"),
        )?;
        require_success(
            "Axiom UI Host Android extension temporary-file cleanup",
            &adb_command(device, ["shell", "rm", "-f", &remote]).output()?,
        )?;
    }
    Ok(())
}

fn android_private_text(device: &str, name: &str) -> Option<String> {
    android_run_as(device, &format!("cat files/axiom-ui-host/{name}")).ok()
}

fn previous_android_graph_revision(device: &str) -> Option<String> {
    if let Some(graph) = android_private_text(device, NATIVE_APPLIED_GRAPH_MARKER) {
        if !graph.trim().is_empty() {
            return Some(graph.trim().to_string());
        }
    }
    android_private_text(device, "axiom.app.ack.json")
        .and_then(|text| serde_json::from_str::<serde_json::Value>(&text).ok())
        .and_then(|ack| acknowledged_native_graph(&ack))
}

fn next_android_delivery_sequence(device: &str, fallback: u64) -> u64 {
    ["axiom.app.revision.json", "axiom.app.ack.json"]
        .into_iter()
        .filter_map(|name| android_private_text(device, name))
        .filter_map(|text| serde_json::from_str::<serde_json::Value>(&text).ok())
        .filter_map(|value| value["sequence"].as_u64())
        .max()
        .unwrap_or(0)
        .saturating_add(1)
        .max(fallback)
}

fn wait_for_android_acknowledgement(
    device: &str,
    delivery_sequence: u64,
    graph_revision: &str,
) -> Result<IosDeliveryAcknowledgement> {
    let deadline = Instant::now() + Duration::from_secs(75);
    while Instant::now() < deadline {
        if let Some(text) = android_private_text(device, "axiom.app.ack.json") {
            let ack = serde_json::from_str::<serde_json::Value>(&text).unwrap_or_default();
            if let Some(result) =
                parse_ios_acknowledgement(&ack, delivery_sequence, graph_revision)?
            {
                return Ok(result);
            }
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    bail!("AXIOM_UI_HOST_ACK_TIMEOUT: the Android Emulator host did not acknowledge native UI revision {delivery_sequence}. Run `axiom ui host recover --target android`, keep the Emulator open, and retry.")
}

fn recover_android_host() -> Result<()> {
    let device = select_android_emulator()?;
    if !android_host_installed(&device)? {
        bail!("AXIOM_UI_RECOVER_HOST_NOT_INSTALLED: install or run the Axiom UI Host on the selected Android Emulator first");
    }
    android_run_as(
        &device,
        "rm -f files/axiom-ui-host/axiom.app.revision.json files/axiom-ui-host/axiom.app.ack.json",
    )?;
    let _ = adb_command(
        &device,
        ["shell", "am", "force-stop", ANDROID_HOST_BUNDLE_ID],
    )
    .output()?;
    require_success(
        "Axiom UI Host Android recovery launch",
        &adb_command(
            &device,
            [
                "shell",
                "am",
                "start",
                "-n",
                ANDROID_HOST_ACTIVITY_COMPONENT,
            ],
        )
        .output()?,
    )?;
    println!("Recovered the Android UI Host: restarted the app and cleared only stale delivery control records. The next `axiom run` will publish the current last-good bundle.");
    Ok(())
}

fn native_delivery_plan(
    event: &HotReloadEvent,
    restart_required: bool,
) -> (IosDeliveryMode, Option<String>) {
    if restart_required && matches!(event.outcome, HotReloadOutcome::AppliedStatePreserved) {
        return (
            IosDeliveryMode::StateResetTemplate,
            Some(
                "native runtime configuration or host changed; explicit state reset required"
                    .to_string(),
            ),
        );
    }
    match native_reload_directive(event) {
        NativeReloadDirective::StatePreservingPatch => {
            (IosDeliveryMode::StatePreservingPatch, None)
        }
        NativeReloadDirective::InitialTemplate => (
            IosDeliveryMode::StateResetTemplate,
            Some("initial native template load".to_string()),
        ),
        NativeReloadDirective::StateResetTemplate { reason } => {
            (IosDeliveryMode::StateResetTemplate, Some(reason))
        }
        NativeReloadDirective::RetainLastGood => (
            IosDeliveryMode::StateResetTemplate,
            Some("invalid edit retained the prior last-good graph".to_string()),
        ),
    }
}

fn previous_ios_graph_revision(support: &Path) -> Option<String> {
    if let Ok(graph) = std::fs::read_to_string(support.join(NATIVE_APPLIED_GRAPH_MARKER)) {
        if !graph.trim().is_empty() {
            return Some(graph.trim().to_string());
        }
    }
    std::fs::read_to_string(support.join("axiom.app.ack.json"))
        .ok()
        .and_then(|text| serde_json::from_str::<serde_json::Value>(&text).ok())
        .and_then(|ack| acknowledged_native_graph(&ack))
}

fn acknowledged_native_graph(ack: &serde_json::Value) -> Option<String> {
    match ack["status"].as_str() {
        Some("applied_state_preserved" | "applied_state_reset") => {
            ack["graphRevision"].as_str().map(str::to_string)
        }
        _ => None,
    }
}

fn next_ios_delivery_sequence(support: &Path, fallback: u64) -> u64 {
    let previous = ["axiom.app.revision.json", "axiom.app.ack.json"]
        .into_iter()
        .filter_map(|name| std::fs::read_to_string(support.join(name)).ok())
        .filter_map(|text| serde_json::from_str::<serde_json::Value>(&text).ok())
        .filter_map(|value| value["sequence"].as_u64())
        .max()
        .unwrap_or(0);
    previous.saturating_add(1).max(fallback)
}

fn ios_host_data_container(device: &str) -> Result<Option<String>> {
    ios_host_container(device, "data")
}

fn ios_host_container(device: &str, kind: &str) -> Result<Option<String>> {
    let output = Command::new("xcrun")
        .args([
            "simctl",
            "get_app_container",
            device,
            IOS_HOST_BUNDLE_ID,
            kind,
        ])
        .output()
        .context("cannot inspect the Axiom UI Host Simulator container")?;
    if output.status.success() {
        return Ok(Some(
            String::from_utf8(output.stdout)
                .context("Axiom UI Host Simulator container path is not UTF-8")?,
        ));
    }
    Ok(None)
}

fn extract_ios_host_application(archive: &Path, version: &str) -> Result<PathBuf> {
    extract_ios_host_application_in(archive, version, &ui_cache_root()?)
}

fn extract_ios_host_application_in(archive: &Path, version: &str, cache: &Path) -> Result<PathBuf> {
    if !archive.is_file() {
        bail!(
            "installed iOS UI Host archive is missing: {}",
            archive.display()
        );
    }
    let archive_digest = sha256_file(archive)?;
    let parent = cache.join("installed-hosts/ios").join(version);
    let root = parent.join(&archive_digest);
    let app = root.join("AxiomUIHost.app");
    let valid = || -> bool {
        let Ok(marker) = std::fs::read_to_string(root.join("extraction.json")) else {
            return false;
        };
        let Ok(marker) = serde_json::from_str::<serde_json::Value>(&marker) else {
            return false;
        };
        let Some(expected) = marker["executableSha256"].as_str() else {
            return false;
        };
        marker["archiveSha256"].as_str() == Some(archive_digest.as_str())
            && sha256_file(&app.join("AxiomUIHost")).ok().as_deref() == Some(expected)
    };
    if valid() {
        return Ok(app);
    }
    std::fs::create_dir_all(&parent)?;
    let staging = tempfile::Builder::new()
        .prefix(".extract-")
        .tempdir_in(&parent)?;
    require_success(
        "Axiom UI Host archive extraction",
        &Command::new("ditto")
            .args([
                "-x",
                "-k",
                archive.to_string_lossy().as_ref(),
                staging.path().to_string_lossy().as_ref(),
            ])
            .output()?,
    )?;
    let staged_app = staging.path().join("AxiomUIHost.app");
    let executable_digest = sha256_file(&staged_app.join("AxiomUIHost"))
        .context("Axiom UI Host archive did not contain the host executable")?;
    std::fs::write(
        staging.path().join("extraction.json"),
        serde_json::to_vec(&serde_json::json!({
            "archiveSha256":archive_digest, "executableSha256":executable_digest
        }))?,
    )?;
    if valid() {
        return Ok(app);
    }
    if root.exists() {
        // Retain an incomplete/corrupt generated cache for diagnosis. Never
        // reuse a version-only extraction or install partially extracted bytes.
        let quarantine = parent.join(format!(".invalid-{}", uuid::Uuid::new_v4()));
        std::fs::rename(&root, quarantine)?;
    }
    if let Err(error) = std::fs::rename(staging.path(), &root) {
        if !valid() {
            return Err(error.into());
        }
    }
    Ok(app)
}

fn select_ios_simulator() -> Result<String> {
    let output = command_stdout(
        "iOS Simulator device discovery",
        Command::new("xcrun").args(["simctl", "list", "devices", "available", "-j"]),
    )?;
    let devices: serde_json::Value =
        serde_json::from_str(&output).context("iOS Simulator returned invalid device metadata")?;
    let mut available = devices["devices"]
        .as_object()
        .into_iter()
        .flat_map(|runtimes| runtimes.values())
        .flat_map(|value| value.as_array().into_iter().flatten())
        .filter(|device| {
            device["isAvailable"].as_bool().unwrap_or(false)
                && device["name"].as_str().unwrap_or("").contains("iPhone")
        })
        .collect::<Vec<_>>();
    available.sort_by_key(|device| {
        (
            !matches!(device["state"].as_str(), Some("Booted")),
            device["name"].as_str().unwrap_or("").to_string(),
        )
    });
    available.first().and_then(|device| device["udid"].as_str()).map(str::to_string)
        .ok_or_else(|| anyhow::anyhow!("AXIOM_UI_SIMULATOR_MISSING: install an iOS Simulator runtime, then rerun `axiom run`"))
}

fn wait_for_ios_acknowledgement(
    support: &Path,
    delivery_sequence: u64,
    graph_revision: &str,
) -> Result<IosDeliveryAcknowledgement> {
    let deadline = Instant::now() + Duration::from_secs(75);
    let path = support.join("axiom.app.ack.json");
    while Instant::now() < deadline {
        if let Ok(text) = std::fs::read_to_string(&path) {
            let ack: serde_json::Value = serde_json::from_str(&text).unwrap_or_default();
            if let Some(result) =
                parse_ios_acknowledgement(&ack, delivery_sequence, graph_revision)?
            {
                return Ok(result);
            }
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    bail!("AXIOM_UI_HOST_ACK_TIMEOUT: the host launched but did not acknowledge native UI revision {delivery_sequence}. Run `axiom ui host recover --target ios`, keep the Simulator open, and retry.")
}

fn parse_ios_acknowledgement(
    ack: &serde_json::Value,
    delivery_sequence: u64,
    graph_revision: &str,
) -> Result<Option<IosDeliveryAcknowledgement>> {
    if ack["format"] != "axiom-ui-host-ack/v2"
        || ack["sequence"].as_u64() != Some(delivery_sequence)
        || ack["graphRevision"].as_str() != Some(graph_revision)
    {
        return Ok(None);
    }
    match ack["status"].as_str() {
        Some("applied_state_preserved") => Ok(Some(IosDeliveryAcknowledgement::AppliedStatePreserved)),
        Some("applied_state_reset") => {
            let reason = ack["reason"]
                .as_str()
                .unwrap_or("the host applied a full template reload");
            Ok(Some(IosDeliveryAcknowledgement::AppliedStateReset {
                reason: reason.to_string(),
            }))
        }
        Some("rejected_last_good") => bail!(
            "AXIOM_UI_HOST_REJECTED_LAST_GOOD: the native host rejected revision {delivery_sequence} and retained its prior bundle: {}",
            ack["reason"].as_str().unwrap_or("no reason provided")
        ),
        Some("failed_reload") => bail!(
            "AXIOM_UI_HOST_RELOAD_FAILED: native revision {delivery_sequence} began its state handoff but did not complete: {}",
            ack["reason"].as_str().unwrap_or("no reason provided")
        ),
        Some(status) => bail!(
            "AXIOM_UI_HOST_ACK_INVALID: native host returned unsupported acknowledgement status `{status}`"
        ),
        None => Ok(None),
    }
}

fn atomic_copy(source: &Path, destination: &Path) -> Result<()> {
    let temporary = destination.with_extension("bundle.tmp");
    std::fs::copy(source, &temporary)?;
    std::fs::rename(&temporary, destination)?;
    Ok(())
}

/// Stage only compiler-owned, content-addressed extension facts below the
/// private host directory. A module update receives a new digest path, so an
/// old running bundle can never observe partially replaced bytes.
fn stage_extension_files(root: &Path, files: &BTreeMap<String, Vec<u8>>) -> Result<()> {
    for (relative, bytes) in files {
        validate_extension_artifact_path(relative)?;
        let destination = root.join(relative);
        let parent = destination
            .parent()
            .expect("validated extension artifact has a parent");
        std::fs::create_dir_all(parent)?;
        let temporary = destination.with_extension("extension.tmp");
        std::fs::write(&temporary, bytes)?;
        std::fs::rename(&temporary, &destination)?;
        if sha256_file(&destination)? != sha256_bytes(bytes) {
            bail!("AXIOM_UI_EXTENSION_DELIVERY: staged artifact `{relative}` did not retain its verified digest");
        }
    }
    Ok(())
}

fn validate_extension_artifact_path(path: &str) -> Result<()> {
    let relative = Path::new(path);
    if !path.starts_with("runtime/extensions/")
        || relative.is_absolute()
        || !relative
            .components()
            .all(|component| matches!(component, Component::Normal(_)))
    {
        bail!("AXIOM_UI_EXTENSION_DELIVERY: unsafe extension artifact path `{path}`");
    }
    Ok(())
}

fn atomic_json(path: &Path, value: &serde_json::Value) -> Result<()> {
    let temporary = path.with_extension("json.tmp");
    std::fs::write(&temporary, serde_json::to_vec(value)?)?;
    std::fs::rename(&temporary, path)?;
    Ok(())
}

fn require_success(label: &str, output: &Output) -> Result<()> {
    if output.status.success() {
        return Ok(());
    }
    let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
    let stdout = String::from_utf8_lossy(&output.stdout).trim().to_string();
    bail!(
        "{label} failed: {}",
        if stderr.is_empty() { stdout } else { stderr }
    );
}

fn command_stdout(label: &str, command: &mut Command) -> Result<String> {
    let output = command.output()?;
    require_success(label, &output)?;
    String::from_utf8(output.stdout).with_context(|| format!("{label} returned non-UTF-8 output"))
}

const LYNX_TSCONFIG: &str = r#"{
  "compilerOptions": {
    "jsx": "react-jsx",
    "jsxImportSource": "@lynx-js/react",
    "module": "esnext",
    "moduleResolution": "bundler",
    "strict": true,
    "skipLibCheck": true
  },
  "exclude": ["dist"]
}
"#;

const LYNX_RSPEEDY_CONFIG: &str =
    include_str!("../../../../axiom-ui-host/toolchain/lynx.config.mjs");
const LYNX_NATIVE_TOUCH_PLUGIN: &str =
    include_str!("../../../../axiom-ui-host/toolchain/acore-native-touch.mjs");

async fn ensure_ui_host(target: UiTarget) -> Result<UiHostInstallation> {
    let existing = read_ui_host(target)?;
    let web_archive_is_current = existing
        .as_ref()
        .map(web_host_archive_is_current)
        .transpose()?
        .unwrap_or(false);
    let needs_replacement = matches!(
        existing.as_ref().and_then(|host| host.artifact.as_ref()),
        Some(artifact) if artifact.version == "0.0.0-validation"
    ) || existing
        .as_ref()
        .is_some_and(|host| !host_supports_delivery(host))
        || (target == UiTarget::Web && !web_archive_is_current);
    if let Some(host) = existing.as_ref().filter(|_| !needs_replacement) {
        return Ok(host.clone());
    }
    if needs_replacement {
        let version = existing
            .as_ref()
            .and_then(|host| host.artifact.as_ref())
            .map(|artifact| artifact.version.as_str())
            .unwrap_or("local development host");
        println!(
            "The installed UI Host ({version}) cannot render current development bundles for {}.",
            target.as_str()
        );
    } else {
        println!("UI Host for {} is not installed.", target.as_str());
    }
    let install = Confirm::with_theme(&ColorfulTheme::default())
        .with_prompt("Install the latest verified UI Host now?")
        .default(true)
        .interact()?;
    if !install {
        bail!(
            "UI Host installation was skipped. Run `axiom ui host install --target {}` when ready.",
            target.as_str()
        );
    }
    install_ui_host(target, None, None, None, false).await?;
    let installed = read_ui_host(target)?
        .ok_or_else(|| anyhow::anyhow!("UI Host installation did not create a host record"))?;
    if !host_supports_delivery(&installed) {
        let version = installed
            .artifact
            .as_ref()
            .map(|value| value.version.as_str())
            .unwrap_or("local development host");
        bail!("AXIOM_UI_HOST_UPGRADE_REQUIRED: installed UI Host {version} does not implement the current delivery and rendering contract. Publish and install Axiom UI Host {} or later.", host_protocol_minimum(target));
    }
    if target == UiTarget::Web && !web_host_archive_is_current(&installed)? {
        bail!(
            "AXIOM_UI_HOST_WEB_INCOMPATIBLE: the installed web UI Host release does not contain the current browser extension runtime. Install a newly built signed web host release before running this application."
        );
    }
    Ok(installed)
}

async fn install_ui_host(
    target: UiTarget,
    release_manifest: Option<PathBuf>,
    variant: Option<String>,
    host_root: Option<PathBuf>,
    non_interactive: bool,
) -> Result<()> {
    if let Some(manifest) = release_manifest {
        return install_released_ui_host(target, &manifest, variant, non_interactive);
    }
    if host_root.is_none() {
        return install_latest_released_ui_host(target, variant).await;
    }
    let host_root = host_root.expect("checked above");
    if !host_root.is_dir() {
        bail!(
            "UI Host source directory does not exist: {}",
            host_root.display()
        );
    }
    let record = UiHostInstallation {
        format: "axiom-ui-host/v1".to_string(),
        target: target.as_str().to_string(),
        host_root: canonical_or_original(&host_root),
        artifact: None,
        // Local source registrations are intentionally not trusted as a
        // development transport. A signed release must identify its protocol.
        delivery_adapter_ready: false,
        toolchain: None,
        compatibility: None,
    };
    let path = ui_host_record_path(target)?;
    let parent = path.parent().expect("host record has parent");
    std::fs::create_dir_all(parent)?;
    std::fs::write(
        &path,
        format!("{}\n", serde_json::to_string_pretty(&record)?),
    )?;
    println!("UI Host setup saved for {}.", target.as_str());
    println!("Host source: {}", record.host_root.display());
    println!("The host is registered for compiler development. Install a signed release to use native bundle delivery.");
    Ok(())
}

async fn install_latest_released_ui_host(
    target: UiTarget,
    requested_variant: Option<String>,
) -> Result<()> {
    install_selected_released_ui_host(target, requested_variant, None).await
}

async fn install_selected_released_ui_host(
    target: UiTarget,
    requested_variant: Option<String>,
    requested_version: Option<String>,
) -> Result<()> {
    if target == UiTarget::Ios && std::env::consts::ARCH != "aarch64" {
        bail!("the current Axiom iOS Simulator host release supports Apple Silicon Macs only; an x86_64 simulator host release is required for this machine");
    }
    let client = reqwest::Client::builder()
        .user_agent(format!("axiom-cli/{}", env!("CARGO_PKG_VERSION")))
        .build()
        .context("cannot create the UI Host release client")?;
    let release_progress = ui_host_spinner(format!(
        "Checking the latest verified {} UI Host release...",
        target.as_str()
    ));
    let release = if let Some(version) = &requested_version {
        if ui_host_release_version(&format!("{UI_HOST_RELEASE_TAG_PREFIX}{version}")).is_none() {
            bail!("UI Host version must be an exact stable X.Y.Z");
        }
        client.get(format!("https://api.github.com/repos/{UI_HOST_GITHUB_REPOSITORY}/releases/tags/{UI_HOST_RELEASE_TAG_PREFIX}{version}"))
            .send().await?.error_for_status()?.json::<GitHubRelease>().await.map_err(Into::into)
    } else {
        compatible_ui_host_release(&client, target, requested_variant.as_deref()).await
    };
    release_progress.finish_and_clear();
    let release = release?;
    let (manifest_path, manifest) = signed_ui_host_metadata(&client, &release, target).await?;
    let download_dir = manifest_path
        .parent()
        .context("manifest has no directory")?
        .to_path_buf();
    // Do this before downloading the target artifact or replacing an installed
    // record. Otherwise a developer is prompted to "install the latest" and
    // ends up repeatedly downloading the same legacy release that the active
    // CLI deliberately cannot use for native development delivery.
    if !version_at_least(&manifest.version, host_protocol_minimum(target)) {
        bail!(
            "AXIOM_UI_HOST_RELEASE_TOO_OLD: the latest verified {} UI Host release ({}) predates the current delivery and rendering contract. Publish Axiom UI Host {} or later, then rerun this command. The installed host was not changed.",
            target.as_str(),
            manifest.version,
            host_protocol_minimum(target),
        );
    }
    let selected = select_release_asset(&manifest, target, requested_variant.as_deref(), true)?;
    let release_asset = release
        .assets
        .iter()
        .find(|asset| asset.name == selected.file)
        .ok_or_else(|| {
            anyhow::anyhow!(
                "Axiom UI Host release {} is missing declared asset {}",
                release.tag_name,
                selected.file
            )
        })?;
    std::fs::write(
        download_dir.join(&selected.file),
        download_release_asset(&client, release_asset).await?,
    )?;

    install_released_ui_host(target, &manifest_path, requested_variant, true)
}

async fn download_release_asset(
    client: &reqwest::Client,
    asset: &GitHubReleaseAsset,
) -> Result<Vec<u8>> {
    let response = client
        .get(&asset.browser_download_url)
        .send()
        .await
        .with_context(|| format!("cannot download Axiom UI Host asset {}", asset.name))?
        .error_for_status()
        .with_context(|| format!("cannot download Axiom UI Host asset {}", asset.name))?;
    let capacity = response
        .content_length()
        .and_then(|size| usize::try_from(size).ok())
        .unwrap_or_default();
    let progress = ui_host_download_progress(&asset.name, response.content_length());
    let mut bytes = Vec::with_capacity(capacity);
    let mut stream = response.bytes_stream();
    while let Some(chunk) = stream.next().await {
        let chunk = match chunk {
            Ok(chunk) => chunk,
            Err(error) => {
                progress.finish_and_clear();
                return Err(error)
                    .with_context(|| format!("cannot read Axiom UI Host asset {}", asset.name));
            }
        };
        progress.inc(chunk.len() as u64);
        bytes.extend_from_slice(&chunk);
    }
    progress.finish_and_clear();
    Ok(bytes)
}

fn install_released_ui_host(
    target: UiTarget,
    manifest_path: &Path,
    requested_variant: Option<String>,
    non_interactive: bool,
) -> Result<()> {
    let progress = ui_host_spinner(format!(
        "Verifying signed {} UI Host release...",
        target.as_str()
    ));
    let manifest_path = canonical_or_original(manifest_path);
    verify_release_manifest_signature(&manifest_path)?;
    let manifest = serde_json::from_str::<UiHostReleaseManifest>(
        &std::fs::read_to_string(&manifest_path).with_context(|| {
            format!(
                "cannot read UI Host release manifest {}",
                manifest_path.display()
            )
        })?,
    )?;
    if manifest.format != "axiom-ui-host-release/v1" || manifest.version.trim().is_empty() {
        bail!(
            "unsupported or incomplete UI Host release manifest: {}",
            manifest_path.display()
        );
    }
    let version = manifest.version.clone();
    let delivery_adapter_ready = version_at_least(&version, host_protocol_minimum(target));
    let asset = select_release_asset(
        &manifest,
        target,
        requested_variant.as_deref(),
        non_interactive,
    )?;
    let source = manifest_path
        .parent()
        .unwrap_or_else(|| Path::new("."))
        .join(&asset.file);
    if !source.is_file() {
        progress.finish_and_clear();
        bail!("UI Host release asset is missing: {}", source.display());
    }
    progress.set_message(format!("Verifying {} checksum...", asset.file));
    let actual = sha256_file(&source)?;
    if actual != asset.sha256 {
        progress.finish_and_clear();
        bail!(
            "UI Host release asset checksum mismatch for {}",
            source.display()
        );
    }
    progress.set_message(format!("Installing {} UI Host archive...", target.as_str()));
    let host_root = host_lifecycle::retain(
        target,
        &manifest_path,
        &source,
        &version,
        &asset.variant,
        &actual,
    )?;
    let installed_asset = host_root.join(&asset.file);
    let record = UiHostInstallation {
        format: "axiom-ui-host/v1".to_string(),
        target: target.as_str().to_string(),
        host_root: canonical_or_original(&host_root),
        artifact: Some(UiHostArtifact {
            version,
            variant: asset.variant.clone(),
            file: asset.file.clone(),
            sha256: asset.sha256.clone(),
        }),
        delivery_adapter_ready,
        toolchain: manifest.toolchain.clone(),
        compatibility: asset.compatibility.clone(),
    };
    host_lifecycle::commit(target, &record)?;
    progress.finish_and_clear();
    println!(
        "Verified and installed Axiom UI Host {} ({}) for {}.",
        record.artifact.as_ref().expect("set above").version,
        record.artifact.as_ref().expect("set above").variant,
        target.as_str()
    );
    println!("Host archive: {}", installed_asset.display());
    if record.delivery_adapter_ready {
        if target == UiTarget::Web {
            println!("Browser delivery and the embedded Axiom Runtime WASM are ready for this host release.");
        } else {
            println!("Native bundle delivery is ready for this host release.");
        }
    } else {
        println!(
            "This host release predates native bundle delivery. Publish {} or later.",
            host_protocol_minimum(target)
        );
    }
    Ok(())
}

fn select_release_asset<'a>(
    manifest: &'a UiHostReleaseManifest,
    target: UiTarget,
    requested_variant: Option<&str>,
    non_interactive: bool,
) -> Result<&'a UiHostReleaseAsset> {
    let candidates: Vec<&UiHostReleaseAsset> = manifest
        .assets
        .iter()
        .filter(|asset| asset.target == target.as_str())
        .collect();
    if candidates.is_empty() {
        bail!(
            "UI Host release {} has no {} asset",
            manifest.version,
            target.as_str()
        );
    }
    let asset = if let Some(variant) = requested_variant {
        candidates
            .into_iter()
            .find(|asset| asset.variant == variant)
            .ok_or_else(|| {
                anyhow::anyhow!(
                    "UI Host release {} has no {} `{}` variant",
                    manifest.version,
                    target.as_str(),
                    variant
                )
            })?
    } else if candidates.len() == 1 {
        candidates[0]
    } else if non_interactive {
        bail!(
            "UI Host release {} has multiple {} variants; pass `--variant <name>`",
            manifest.version,
            target.as_str()
        );
    } else {
        let options: Vec<String> = candidates
            .iter()
            .map(|asset| asset.variant.clone())
            .collect();
        let selection = dialoguer::Select::with_theme(&ColorfulTheme::default())
            .with_prompt(format!("Select {} UI Host variant", target.as_str()))
            .items(&options)
            .default(0)
            .interact()?;
        candidates[selection]
    };
    if !is_safe_asset_name(&asset.file)
        || !is_sha256(&asset.sha256)
        || !is_safe_variant(&asset.variant)
    {
        bail!(
            "UI Host release manifest contains an unsafe {} asset entry",
            target.as_str()
        );
    }
    check_release_frontend(manifest, asset, target)?;
    Ok(asset)
}

fn check_release_frontend(
    manifest: &UiHostReleaseManifest,
    asset: &UiHostReleaseAsset,
    target: UiTarget,
) -> Result<()> {
    if manifest.format != "axiom-ui-host-release/v1" {
        bail!("LYNX_BUNDLE_INCOMPATIBLE: unsupported host manifest reader version");
    }
    if let Some(qualification) = &manifest.lynx_qualification {
        let metadata = manifest.toolchain.as_ref().context(
            "LYNX_BUNDLE_INCOMPATIBLE: qualification requires signed toolchain metadata",
        )?;
        let targets = qualification["requiredTargets"]
            .as_array()
            .context("LYNX_BUNDLE_INCOMPATIBLE: missing qualified target matrix")?;
        let actual: BTreeSet<&str> = targets.iter().filter_map(|v| v.as_str()).collect();
        let required = BTreeSet::from(["compiler", "browser", "ios-simulator", "android-emulator"]);
        if qualification["format"] != "axiom-lynx-public-qualification/v1"
            || qualification["result"] != "passed"
            || qualification["frontendToolchainId"].as_str()
                != Some(metadata.frontend_toolchain_id.as_str())
            || actual != required
            || targets.len() != required.len()
            || qualification["authentication"] != "authenticated-local-producer"
            || [
                "candidateId",
                "sourceManifestId",
                "policyId",
                "qualificationId",
                "attachmentId",
                "priorBaselineToolchainId",
            ]
            .iter()
            .any(|key| {
                qualification[*key]
                    .as_str()
                    .is_none_or(|value| !value.starts_with("sha256:") || !is_sha256(&value[7..]))
            })
        {
            bail!("LYNX_BUNDLE_INCOMPATIBLE: signed host qualification is incomplete or bound to a different toolchain");
        }
        let approved = BTreeSet::from([
            metadata.frontend_toolchain_id.as_str(),
            qualification["priorBaselineToolchainId"].as_str().unwrap(),
        ]);
        let accepted = asset
            .compatibility
            .as_ref()
            .context("LYNX_BUNDLE_INCOMPATIBLE: qualification requires target compatibility")?
            .accepted_bundle_toolchain_ids
            .iter()
            .map(String::as_str)
            .collect::<BTreeSet<_>>();
        if accepted != approved {
            bail!("LYNX_BUNDLE_INCOMPATIBLE: signed accepted compiler IDs differ from the qualified compatibility matrix");
        }
    }
    match (&manifest.toolchain, &asset.compatibility) {
        (Some(metadata), Some(compatibility)) => {
            frontend_toolchain::check_host_metadata(metadata, compatibility, target.as_str(), &asset.file, &asset.sha256)
                .map_err(anyhow::Error::msg)?;
            if manifest.engine.as_ref().map(|engine| engine.commit.as_str()) != Some(metadata.engine_commit.as_str()) {
                bail!("LYNX_BUNDLE_INCOMPATIBLE: signed manifest engine and toolchain metadata disagree");
            }
        }
        (None, None) if manifest.engine.as_ref().is_some_and(|engine|
            frontend_toolchain::allows_legacy_host(&manifest.version, Some(&engine.commit))) => {}
        _ => bail!("LYNX_BUNDLE_INCOMPATIBLE: missing, partial or unknown host metadata for release {}; install a signed host/CLI with a supported compatibility record", manifest.version),
    }
    Ok(())
}

fn check_installed_frontend(host: &UiHostInstallation, target: UiTarget) -> Result<()> {
    let Some(artifact) = &host.artifact else {
        return Ok(());
    };
    match (&host.toolchain, &host.compatibility) {
        (Some(metadata), Some(compatibility)) => {
            frontend_toolchain::check_host_metadata(metadata, compatibility, target.as_str(), &artifact.file, &artifact.sha256)
                .map_err(anyhow::Error::msg)?;
        }
        (None, None) if frontend_toolchain::allows_legacy_host(&artifact.version, None) => {}
        _ => bail!("LYNX_BUNDLE_INCOMPATIBLE: installed {} host {} has missing or unsupported toolchain metadata; install a compatible signed release", target.as_str(), artifact.version),
    }
    Ok(())
}

fn verify_release_manifest_signature(manifest: &Path) -> Result<()> {
    let public_key = std::env::var("AXIOM_UI_HOST_SIGNING_PUBLIC_KEY_HEX")
        .unwrap_or_else(|_| UI_HOST_RELEASE_PUBLIC_KEY_HEX.to_string());
    let public_key: [u8; 32] = decode_hex(&public_key)?
        .try_into()
        .map_err(|_| anyhow::anyhow!("UI Host public key must be 32 bytes"))?;
    let signature_path = PathBuf::from(format!("{}.sig", manifest.display()));
    let signature: [u8; 64] = decode_hex(
        std::fs::read_to_string(&signature_path)
            .with_context(|| {
                format!(
                    "UI Host manifest signature is missing: {}",
                    signature_path.display()
                )
            })?
            .trim(),
    )?
    .try_into()
    .map_err(|_| anyhow::anyhow!("UI Host manifest signature must be 64 bytes"))?;
    VerifyingKey::from_bytes(&public_key)?
        .verify(
            &std::fs::read(manifest)?,
            &Signature::from_bytes(&signature),
        )
        .map_err(|_| anyhow::anyhow!("UI Host manifest signature verification failed"))
}

fn decode_hex(value: &str) -> Result<Vec<u8>> {
    if !value.len().is_multiple_of(2) {
        bail!("hex value must have an even length");
    }
    (0..value.len())
        .step_by(2)
        .map(|index| {
            u8::from_str_radix(&value[index..index + 2], 16)
                .map_err(|_| anyhow::anyhow!("invalid hexadecimal value"))
        })
        .collect()
}

fn is_safe_asset_name(value: &str) -> bool {
    !value.is_empty()
        && !value.contains('/')
        && !value.contains('\\')
        && value != "."
        && value != ".."
}

fn is_sha256(value: &str) -> bool {
    value.len() == 64
        && value
            .bytes()
            .all(|byte| byte.is_ascii_hexdigit() && !byte.is_ascii_uppercase())
}

fn is_safe_variant(value: &str) -> bool {
    !value.is_empty()
        && value
            .bytes()
            .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'-')
}

fn sha256_file(path: &Path) -> Result<String> {
    use std::io::Read;
    let mut file = std::fs::File::open(path)?;
    let mut hash = Sha256::new();
    let mut buffer = [0_u8; 32 * 1024];
    loop {
        let read = file.read(&mut buffer)?;
        if read == 0 {
            break;
        }
        hash.update(&buffer[..read]);
    }
    Ok(format!("{:x}", hash.finalize()))
}

fn read_ui_host(target: UiTarget) -> Result<Option<UiHostInstallation>> {
    let path = ui_host_record_path(target)?;
    if !path.is_file() {
        return Ok(None);
    }
    let host = serde_json::from_str::<UiHostInstallation>(&std::fs::read_to_string(&path)?)?;
    if host.format != "axiom-ui-host/v1"
        || host.target != target.as_str()
        || !host.host_root.is_dir()
    {
        return Ok(None);
    }
    check_installed_frontend(&host, target)?;
    if let Some(artifact) = &host.artifact {
        let controlled = std::env::var("AXIOM_UI_ALLOW_UNSIGNED_QUALIFICATION").as_deref()
            == Ok("1")
            && std::env::var_os("AXIOM_UI_CACHE_ROOT").is_some()
            && host.host_root
                == ui_host_record_path(target)?
                    .parent()
                    .unwrap()
                    .join("qualification");
        if controlled {
            let provenance =
                axiom_ui_cache_base()?.join(format!("{}-fixture-provenance.json", target.as_str()));
            let recorded:serde_json::Value = serde_json::from_slice(&std::fs::read(provenance)
                .context("LYNX_BUNDLE_INCOMPATIBLE: unsigned qualification fixture lacks its private provenance")?)?;
            if recorded["record"] != serde_json::to_value(&host)?
                || recorded["actualArchiveSha256"].as_str()
                    != Some(format!("sha256:{}", artifact.sha256).as_str())
                || sha256_file(&host.host_root.join(&artifact.file))? != artifact.sha256
            {
                bail!("LYNX_BUNDLE_INCOMPATIBLE: private qualification fixture record or archive changed");
            }
        } else if host.toolchain.is_none()
            && frontend_toolchain::allows_legacy_host(&artifact.version, None)
        {
            if sha256_file(&host.host_root.join(&artifact.file))? != artifact.sha256 {
                bail!("LYNX_BUNDLE_INCOMPATIBLE: historical transition host bytes changed");
            }
        } else {
            host_lifecycle::validate_record(target,&host).context(
                "LYNX_BUNDLE_INCOMPATIBLE: installed host lacks valid retained signed provenance; reinstall an exact compatible signed release")?;
        }
    }
    Ok(Some(host))
}

fn ui_host_record_path(target: UiTarget) -> Result<PathBuf> {
    Ok(axiom_ui_cache_base()?
        .join("ui-hosts")
        .join(target.as_str())
        .join("host.json"))
}

const STARTER_SOURCE: &str = r#"module starter.app.ui

app Starter { route "/" => Home }

page Home {
  state greeting: String = "Welcome to Axiom"

  action reset() {
    greeting = "Welcome to Axiom"
  }

  view {
    SafeArea {
      View {
        Text(greeting)
        Text("Add a locked contract import when your backend is ready.")
        Button(label: "Reset", on_press: reset)
      }
    }
  }
}
"#;

const STARTER_TEST: &str = "// Starter smoke scenario: `axiom ui test src/main.acore` validates this app's session behavior.\n";

const STARTER_README: &str = r#"# Axiom UI starter

This directory contains only authored Acore source, manifest, and tests. Axiom
keeps UI IR, contract facade, ReactLynx source, CSS, and source maps in memory.

```sh
axiom run src/main.acore --target ios
axiom ui inspect ir src/main.acore --target ios
axiom ui context src/main.acore --target ios
```

`axiom ui doctor` reports native-host readiness. The first `axiom run` offers
to install the latest verified Axiom UI Host automatically; this starter keeps
all compiler output in memory.
"#;

#[cfg(test)]
mod tests {
    use super::*;

    /// w1-p D2: human diagnostics print `file:line:column`.
    #[test]
    fn d2_diagnostic_locations_are_line_and_column() {
        let text = "module a\n  action é = x\nwrites";
        assert_eq!(line_column(text, 0), Some((1, 1)));
        assert_eq!(line_column(text, 9), Some((2, 1)));
        assert_eq!(line_column(text, text.find('=').unwrap()), Some((2, 12)));
        assert_eq!(line_column(text, text.find("writes").unwrap()), Some((3, 1)));
        assert_eq!(line_column(text, text.len()), Some((3, 7)));
        assert_eq!(line_column(text, text.len() + 1), None);
        assert_eq!(line_column(text, text.find('é').unwrap() + 1), None);
    }

    #[test]
    fn default_package_lock_discovery_and_watch_paths_survive_migration() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        std::fs::write(root.join("AxiomDeps.toml"), "type = \"frontend\"").unwrap();
        std::fs::create_dir_all(root.join("pages")).unwrap();
        let source = root.join("pages/App.acore");
        std::fs::write(&source, "source").unwrap();
        assert!(default_component_package_lock(&source).is_none());
        let legacy = root.join("AxiomPackages.lock");
        let lock = axiom_lib::package_resolver::PackageDependencyLock {
            format: axiom_lib::package_resolver::PACKAGE_LOCK_FORMAT.into(),
            targets: vec![PackageTarget::Web],
            packages: BTreeMap::from([(
                "theme".into(),
                axiom_lib::package_resolver::LockedPackage {
                    artifact: "theme.axiom".into(),
                    name: "test.theme".into(),
                    version: "1.0.0".into(),
                    kind: axiom_lib::package::PackageKind::Theme,
                    targets: vec![PackageTarget::Web],
                    dependencies: vec![],
                    artifact_sha256: "0".repeat(64),
                    export_hashes: BTreeMap::from([("primary".into(), "0".repeat(64))]),
                    signature: None,
                    public_key: None,
                    signature_sha256: None,
                    public_key_sha256: None,
                    extension_module: None,
                    foreign_island: None,
                },
            )]),
        };
        axiom_lib::package_resolver::write_package_lock(&legacy, &lock).unwrap();
        assert_eq!(
            default_component_package_lock(&source),
            Some(legacy.clone())
        );
        axiom_lib::project_state::import_legacy(&source).unwrap();
        let hidden = root.join(".axiom/AxiomPackages.lock");
        assert_eq!(
            default_component_package_lock(&source),
            Some(hidden.clone())
        );
        assert_eq!(
            component_package_input_paths(Some(&hidden)).unwrap(),
            vec![hidden.clone(), root.join("theme.axiom")]
        );
        std::fs::write(&hidden, b"corrupt authoritative lock").unwrap();
        assert_eq!(
            default_component_package_lock(&source),
            Some(hidden.clone())
        );
        assert!(component_package_input_paths(Some(&hidden)).is_err());
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn ios_extraction_tracks_archive_bytes_and_repairs_corrupt_cache() {
        let temporary = tempfile::tempdir().unwrap();
        let cache = temporary.path().join("cache");
        let archive = temporary.path().join("host.zip");
        let old = cache.join("installed-hosts/ios/0.6.6/AxiomUIHost.app");
        std::fs::create_dir_all(&old).unwrap();
        std::fs::write(old.join("AxiomUIHost"), b"stale version-only host").unwrap();
        let write = |bytes: &[u8]| {
            write_deterministic_zip(
                &archive,
                &BTreeMap::from([("AxiomUIHost.app/AxiomUIHost".into(), bytes.to_vec())]),
            )
            .unwrap()
        };
        write(b"first host");
        let first = extract_ios_host_application_in(&archive, "0.6.6", &cache).unwrap();
        assert_eq!(
            std::fs::read(first.join("AxiomUIHost")).unwrap(),
            b"first host"
        );
        write(b"second host with the same version");
        let second = extract_ios_host_application_in(&archive, "0.6.6", &cache).unwrap();
        assert_ne!(first, second);
        assert_eq!(
            std::fs::read(second.join("AxiomUIHost")).unwrap(),
            b"second host with the same version"
        );
        std::fs::write(second.join("AxiomUIHost"), b"corrupt cache").unwrap();
        let repaired = extract_ios_host_application_in(&archive, "0.6.6", &cache).unwrap();
        assert_eq!(
            std::fs::read(repaired.join("AxiomUIHost")).unwrap(),
            b"second host with the same version"
        );
        assert_eq!(
            std::fs::read(old.join("AxiomUIHost")).unwrap(),
            b"stale version-only host"
        );
    }

    #[test]
    fn frozen_frontend_resolution_and_explicit_engine_target_agree() {
        assert_eq!(
            sha256_bytes(FRONTEND_PACKAGE_LOCK.as_bytes()),
            FRONTEND_PACKAGE_LOCK_SHA256
        );
        let lock: serde_json::Value = serde_json::from_str(FRONTEND_PACKAGE_LOCK).unwrap();
        for &(name, version, integrity) in FRONTEND_PACKAGES {
            assert_eq!(
                lock["packages"][format!("node_modules/{name}")]["version"],
                version
            );
            assert_eq!(
                lock["packages"][format!("node_modules/{name}")]["integrity"],
                integrity
            );
        }
        assert!(FRONTEND_PACKAGES
            .iter()
            .any(|pin| pin.0 == "@lynx-js/lynx-ui-overlay"));
        assert!(LYNX_RSPEEDY_CONFIG
            .contains(&format!("engineVersion: \"{LYNX_BUNDLE_ENGINE_VERSION}\"")));
        assert_eq!(
            FRONTEND_TOOLCHAIN_ID,
            frontend_toolchain::FRONTEND_TOOLCHAIN_ID
        );
    }

    #[test]
    fn stale_npm_lock_or_installed_primary_package_fails_before_bundling() {
        let root = tempfile::tempdir().unwrap();
        std::fs::write(root.path().join("package.json"), FRONTEND_PACKAGE_JSON).unwrap();
        std::fs::write(root.path().join("package-lock.json"), FRONTEND_PACKAGE_LOCK).unwrap();
        for &(name, version, _) in FRONTEND_PACKAGES {
            let path = root
                .path()
                .join("node_modules")
                .join(name)
                .join("package.json");
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, serde_json::json!({"version": version}).to_string()).unwrap();
        }
        let package = root
            .path()
            .join("node_modules/@lynx-js/lynx-ui/package.json");
        verify_lynx_ui_toolchain(root.path(), &package).unwrap();
        std::fs::write(&package, "{\"version\":\"99.0.0\"}").unwrap();
        assert!(verify_lynx_ui_toolchain(root.path(), &package)
            .unwrap_err()
            .to_string()
            .contains("LYNX_PACKAGE_MISMATCH"));
        std::fs::write(root.path().join("package-lock.json"), "{}").unwrap();
        assert!(verify_lynx_ui_toolchain(root.path(), &package)
            .unwrap_err()
            .to_string()
            .contains("complete npm resolution"));
    }

    #[test]
    fn host_metadata_reader_rejects_partial_or_unknown_legacy_release() {
        let mut release = manifest(vec![asset("web", "browser", "host.zip")]);
        select_release_asset(&release, UiTarget::Web, None, true).unwrap();
        release.toolchain = None;
        assert!(select_release_asset(&release, UiTarget::Web, None, true)
            .unwrap_err()
            .to_string()
            .contains("LYNX_BUNDLE_INCOMPATIBLE"));
        release.assets[0].compatibility = None;
        assert!(select_release_asset(&release, UiTarget::Web, None, true).is_err());
        release.toolchain = Some(frontend_toolchain::supported_metadata());
        assert!(select_release_asset(&release, UiTarget::Web, None, true).is_err());
    }

    #[test]
    fn ui_host_release_tags_are_scoped_to_the_public_artifact_repository() {
        assert_eq!(ui_host_release_version("ui-host-v0.6.7"), Some([0, 6, 7]));
        assert_eq!(ui_host_release_version("ui-host-v0.10.1"), Some([0, 10, 1]));
        assert_eq!(ui_host_release_version("v0.6.7"), None);
        assert_eq!(ui_host_release_version("ui-host-v0.6.7-beta"), None);
    }

    #[test]
    fn web_inspector_hooks_are_noops_without_a_live_configuration() {
        assert!(!WEB_INSPECTOR_DEVELOPMENT_SOURCE
            .contains("model.runtimeConfig.inspector.graphRevision"));
        assert!(WEB_INSPECTOR_DEVELOPMENT_SOURCE.contains("if (!config?.enabled) return"));
        assert!(WEB_INSPECTOR_DEVELOPMENT_SOURCE
            .contains("if (!config?.enabled) return Promise.resolve(null)"));
    }

    #[test]
    fn native_inspector_is_an_explicit_development_instrumentation_step() {
        let project = std::env::temp_dir().join(format!(
            "axiom-native-inspector-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let virtual_root = project.join("virtual");
        std::fs::create_dir_all(&virtual_root).unwrap();
        std::fs::write(
            virtual_root.join("axiom-ui-runtime.tsx"),
            "export const runtime = true;\n",
        )
        .unwrap();
        std::fs::write(
            virtual_root.join("main.tsx"),
            "import { AxiomMotionRoot, AxiomNavigationProvider, AxiomViewportRoot, useAxiomNavigation } from './axiom-ui-runtime';\nroot.render(<AxiomViewportRoot><view /></AxiomViewportRoot>);\n",
        )
        .unwrap();
        std::fs::write(virtual_root.join("axiom-ui.css"), "page{}\n").unwrap();

        let untouched = std::fs::read_to_string(virtual_root.join("main.tsx")).unwrap();
        assert!(!untouched.contains("AxiomInspectorRoot"));
        instrument_native_inspector(&project).unwrap();
        let instrumented = std::fs::read_to_string(virtual_root.join("main.tsx")).unwrap();
        let runtime = std::fs::read_to_string(virtual_root.join("axiom-ui-runtime.tsx")).unwrap();
        assert!(instrumented.contains("<AxiomInspectorRoot><AxiomViewportRoot>"));
        assert!(runtime.contains("axiom-inspector-handshake/v1"));
        assert!(runtime.contains("bindlongpress={pick}"));
        std::fs::remove_dir_all(project).unwrap();
    }

    #[test]
    fn native_runtime_restart_tracks_verified_configuration_lifecycle() {
        assert!(native_runtime_restart_required(
            true,
            false,
            Some("same"),
            "same"
        ));
        assert!(native_runtime_restart_required(
            false,
            true,
            Some("same"),
            "same"
        ));
        assert!(native_runtime_restart_required(false, false, None, "next"));
        assert!(native_runtime_restart_required(
            false,
            false,
            Some("previous"),
            "next"
        ));
        assert!(!native_runtime_restart_required(
            false,
            false,
            Some("same"),
            "same"
        ));
    }

    fn asset(target: &str, variant: &str, file: &str) -> UiHostReleaseAsset {
        let metadata = frontend_toolchain::supported_metadata();
        let native = target != "web";
        UiHostReleaseAsset {
            target: target.to_string(),
            variant: variant.to_string(),
            file: file.to_string(),
            sha256: "a".repeat(64),
            compatibility: Some(HostCompatibility {
                format: "axiom-ui-host-compatibility/v1".into(),
                target: target.into(),
                rendering_backend: if native { "lynx-native" } else { "acore-dom" }.into(),
                artifact: frontend_toolchain::ArtifactIdentity {
                    path: file.into(),
                    sha256: format!("sha256:{}", "a".repeat(64)),
                    media_type: if target == "android" {
                        "application/vnd.android.package-archive"
                    } else {
                        "application/zip"
                    }
                    .into(),
                },
                frontend_toolchain_id: metadata.frontend_toolchain_id.clone(),
                engine_commit: native.then_some(metadata.engine_commit.clone()),
                engine_version: native.then_some(metadata.engine_version.clone()),
                accepted_bundle_toolchain_ids: vec![metadata.frontend_toolchain_id.clone()],
                compatibility: metadata.compatibility,
                minimum_bundle_reader: 1,
            }),
        }
    }

    fn manifest(assets: Vec<UiHostReleaseAsset>) -> UiHostReleaseManifest {
        UiHostReleaseManifest {
            format: "axiom-ui-host-release/v1".to_string(),
            version: "0.6.11".to_string(),
            assets,
            engine: Some(UiHostEngine {
                commit: LYNX_ENGINE_COMMIT.into(),
            }),
            toolchain: Some(frontend_toolchain::supported_metadata()),
            lynx_qualification: None,
        }
    }

    #[test]
    fn delivery_requires_the_phase2_host_release() {
        assert!(!version_at_least("0.1.0", IOS_HOST_PROTOCOL_MINIMUM));
        assert!(!version_at_least("0.1.1", IOS_HOST_PROTOCOL_MINIMUM));
        assert!(!version_at_least("0.2.0", IOS_HOST_PROTOCOL_MINIMUM));
        assert!(!version_at_least("0.3.0", IOS_HOST_PROTOCOL_MINIMUM));
        assert!(!version_at_least("0.5.3", IOS_HOST_PROTOCOL_MINIMUM));
        assert!(!version_at_least("0.5.4", IOS_HOST_PROTOCOL_MINIMUM));
        assert!(!version_at_least("0.5.5", IOS_HOST_PROTOCOL_MINIMUM));
        assert!(!version_at_least("0.5.6", IOS_HOST_PROTOCOL_MINIMUM));
        assert!(!version_at_least("0.6.0", IOS_HOST_PROTOCOL_MINIMUM));
        assert!(!version_at_least("0.6.1", IOS_HOST_PROTOCOL_MINIMUM));
        assert!(!version_at_least("0.6.3", IOS_HOST_PROTOCOL_MINIMUM));
        assert!(!version_at_least("0.6.4", IOS_HOST_PROTOCOL_MINIMUM));
        assert!(!version_at_least("0.6.5", IOS_HOST_PROTOCOL_MINIMUM));
        assert!(version_at_least("0.6.6", IOS_HOST_PROTOCOL_MINIMUM));
        assert!(version_at_least("1.0.0", IOS_HOST_PROTOCOL_MINIMUM));
        assert!(!version_at_least(
            "not-a-release",
            IOS_HOST_PROTOCOL_MINIMUM
        ));
        assert!(!version_at_least("0.5.6", ANDROID_HOST_PROTOCOL_MINIMUM));
        assert!(!version_at_least("0.5.7", ANDROID_HOST_PROTOCOL_MINIMUM));
        assert!(!version_at_least("0.5.8", ANDROID_HOST_PROTOCOL_MINIMUM));
        assert!(!version_at_least("0.6.1", ANDROID_HOST_PROTOCOL_MINIMUM));
        assert!(!version_at_least("0.6.3", ANDROID_HOST_PROTOCOL_MINIMUM));
        assert!(!version_at_least("0.6.4", ANDROID_HOST_PROTOCOL_MINIMUM));
        assert!(!version_at_least("0.6.5", ANDROID_HOST_PROTOCOL_MINIMUM));
        assert!(version_at_least("0.6.6", ANDROID_HOST_PROTOCOL_MINIMUM));
        assert!(!version_at_least("0.6.0", WEB_HOST_PROTOCOL_MINIMUM));
        assert!(!version_at_least("0.6.3", WEB_HOST_PROTOCOL_MINIMUM));
        assert!(!version_at_least("0.6.4", WEB_HOST_PROTOCOL_MINIMUM));
        assert!(version_at_least("0.6.5", WEB_HOST_PROTOCOL_MINIMUM));
    }

    #[test]
    fn native_delivery_materializes_the_embedded_lynx_facade() {
        let project = std::env::temp_dir().join(format!(
            "axiom-ui-embedded-runtime-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .expect("clock after epoch")
                .as_nanos()
        ));
        materialize_runtime_facade_package(&project).expect("materialize embedded facade");
        let index = std::fs::read_to_string(project.join("virtual/axiom-runtime/index.js"))
            .expect("read embedded facade");
        let adapter =
            std::fs::read_to_string(project.join("virtual/axiom-runtime/lynx-adapter.js"))
                .expect("read embedded Lynx adapter");
        assert!(index.contains("export function encodeJsonBase64"));
        assert!(!index.contains("btoa("));
        assert!(adapter.contains("nativeModule.poll"));
        std::fs::remove_dir_all(project).expect("remove embedded facade fixture");
    }

    #[test]
    fn native_bundle_compiler_enables_documented_css_inheritance() {
        assert!(LYNX_RSPEEDY_CONFIG.contains("enableCSSInheritance: true"));
    }

    #[test]
    fn android_forwards_only_loopback_contract_ports() {
        assert_eq!(loopback_port("http://127.0.0.1:8080"), Some(8080));
        assert_eq!(loopback_port("http://localhost/tasks"), Some(80));
        assert_eq!(loopback_port("https://localhost"), Some(443));
        assert_eq!(loopback_port("https://api.example.com"), None);
    }

    #[test]
    fn android_signature_conflicts_are_the_only_install_failures_that_replace_the_dev_host() {
        assert!(android_signature_conflict(
            "Failure [INSTALL_FAILED_UPDATE_INCOMPATIBLE: Existing package signatures do not match]"
        ));
        assert!(android_signature_conflict(
            "signatures do not match newer version"
        ));
        assert!(!android_signature_conflict(
            "Failure [INSTALL_FAILED_INSUFFICIENT_STORAGE]"
        ));
    }

    #[test]
    fn managed_auth_runtime_config_selects_one_environment_and_refuses_native_targets() {
        const ISSUER: &str = "https://auth.axiomcore.dev/0b5e2c1a-9f3d-4c7e-8a21-5d6f7e8a9b0c/1c2d3e4f-5a6b-4c7d-8e9f-0a1b2c3d4e5f";
        const PROD: &str = "https://auth.axiomcore.dev/0b5e2c1a-9f3d-4c7e-8a21-5d6f7e8a9b0c/2d3e4f5a-6b7c-4d8e-9f0a-1b2c3d4e5f6a";
        let root = tempfile::tempdir().unwrap();
        std::fs::write(
            root.path().join("AxiomDeps.toml"),
            format!("type = \"frontend\"\ntargets = [\"web\"]\n\n[auth]\nprovider = \"axiom\"\ncallbackPath = \"/auth/callback\"\nstorage = \"session\"\n\n[auth.environments.development]\nissuer = \"{ISSUER}\"\nredirectOrigin = \"http://127.0.0.1:5173\"\nlogoutUri = \"http://127.0.0.1:5173/signed-out\"\n\n[auth.environments.production]\nissuer = \"{PROD}\"\nredirectOrigin = \"https://shop.example.com\"\n"),
        )
        .unwrap();
        let lock_path = root.path().join(".axiom/dev/axiom.ui.lock.json");
        let source = "module shop.ui\nuse auth Auth from \"axiom\"\napp Shop { route \"/\" => Home }\npage Home {\n mutation logout = Auth.signOut()\n session_actions(sign_out: logout)\n action out() { session sign_out() }\n view { Text(session.status) Button(label: \"Sign out\", on_press: out) }\n}\n";
        let compile = |target| compile_ui_source(source, &UiCompileOptions { target, lock_path: lock_path.clone(), asset_root: None });
        let web = compile(UiTarget::Web);
        assert!(web.is_valid(), "{:?}", web.diagnostics);
        let config = build_verified_runtime_config_value(&web, &lock_path).unwrap();
        assert_eq!(config["contracts"], serde_json::json!([]), "the built-in contract is never a WASM contract");
        let auth = &config["auth"];
        assert_eq!(auth["issuer"], ISSUER);
        assert_eq!(auth["audience"], format!("{ISSUER}/api"));
        assert_eq!(auth["redirectUri"], "http://127.0.0.1:5173/auth/callback");
        assert_eq!(auth["storage"], "session");
        assert_eq!(auth["environment"], "development");
        assert_eq!(auth["identity"], axiom_ui::auth_contract::identity());
        assert!(!serde_json::to_string(&config).unwrap().contains(PROD));
        assert_eq!(auth_runtime_config(&web.ir.as_ref().unwrap().imports[0], &lock_path, "production").unwrap()["issuer"], PROD);
        assert!(auth_runtime_config(&web.ir.as_ref().unwrap().imports[0], &lock_path, "staging").is_err());
        let ios = compile(UiTarget::Ios);
        assert!(!ios.is_valid(), "native targets refuse managed auth at compile time");
        assert!(ios.diagnostics.iter().any(|d| d.code == "AUI468" && d.message.contains("ACORE_AUTH_HOST_UNSUPPORTED")));
        if let Some(ir) = ios.ir.as_ref() {
            assert_eq!(ir.target, UiTarget::Ios);
            let error = build_verified_runtime_config_value(&ios, &lock_path).unwrap_err().to_string();
            assert!(error.contains("ACORE_AUTH_HOST_UNSUPPORTED"), "{error}");
        }
    }

    #[test]
    fn managed_auth_runtime_config_follows_the_imported_contract_version() {
        let root = tempfile::tempdir().unwrap();
        std::fs::write(
            root.path().join("AxiomDeps.toml"),
            "type = \"frontend\"\ntargets = [\"web\"]\n\n[auth]\nprovider = \"axiom\"\ncallbackPath = \"/auth/callback\"\nstorage = \"session\"\n\n[auth.environments.development]\nissuer = \"https://auth.axiomcore.dev/0b5e2c1a-9f3d-4c7e-8a21-5d6f7e8a9b0c/1c2d3e4f-5a6b-4c7d-8e9f-0a1b2c3d4e5f\"\nredirectOrigin = \"http://127.0.0.1:5173\"\n",
        )
        .unwrap();
        let lock_path = root.path().join(".axiom/dev/axiom.ui.lock.json");
        let compile = |source: &str| compile_ui_source(source, &UiCompileOptions { target: UiTarget::Web, lock_path: lock_path.clone(), asset_root: None });
        let v1 = compile("module shop.ui\nuse auth Auth from \"axiom\"\napp Shop { route \"/\" => Home }\npage Home {\n mutation logout = Auth.signOut()\n session_actions(sign_out: logout)\n action out() { session sign_out() }\n view { Text(session.status) Button(label: \"Sign out\", on_press: out) }\n}\n");
        assert!(v1.is_valid(), "{:?}", v1.diagnostics);
        let auth = &build_verified_runtime_config_value(&v1, &lock_path).unwrap()["auth"];
        assert_eq!(auth["contractKey"], axiom_ui::auth_contract::CONTRACT_KEY);
        assert_eq!(auth["identity"], axiom_ui::auth_contract::identity());
        let v2 = compile("module shop.ui\nuse auth Auth from \"axiom\"\napp Shop { route \"/\" => Home }\npage Home {\n query factors = Auth.listFactors()\n view { Text(factors.error?.message ?? \"\") Text(factors.pending ? \"Loading\" : \"Ready\") }\n}\n");
        assert!(v2.is_valid(), "{:?}", v2.diagnostics);
        let ir = v2.ir.as_ref().unwrap();
        assert_eq!(ir.imports[0].alias, axiom_ui::auth_contract::CONTRACT_KEY_V2);
        let auth = &build_verified_runtime_config_value(&v2, &lock_path).unwrap()["auth"];
        assert_eq!(auth["contractKey"], axiom_ui::auth_contract::CONTRACT_KEY_V2);
        assert_eq!(auth["identity"], axiom_ui::auth_contract::identity_v2());
        assert_eq!(auth["identity"], ir.imports[0].artifact_sha256);
        assert_eq!(auth["localName"], "Auth");
        let mut forged = ir.imports[0].clone();
        forged.artifact_sha256 = axiom_ui::auth_contract::identity();
        let error = auth_runtime_config(&forged, &lock_path, "development").unwrap_err().to_string();
        assert!(error.contains("AXIOM_UI_AUTH"), "{error}");
    }

    #[test]
    fn contract_free_native_delivery_does_not_require_a_lock_file() {
        let missing_lock = std::env::temp_dir().join(format!(
            "axiom-ui-missing-lock-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .expect("clock after epoch")
                .as_nanos()
        ));
        let compilation = compile_ui_source(
            "module test.local.ui\napp Test { route \"/\" => Home }\npage Home { view { Text(\"Hello\") } }\n",
            &UiCompileOptions {
                target: UiTarget::Ios,
                lock_path: missing_lock,
                asset_root: None,
            },
        );
        assert!(compilation.is_valid());

        let config =
            build_verified_runtime_config(&compilation, Path::new("missing-axiom.ui.lock.json"))
                .expect("contract-free delivery must use an empty runtime configuration");
        assert!(config.contains(r#""contracts":[]"#));

        let config_value = build_verified_runtime_config_value(
            &compilation,
            Path::new("missing-axiom.ui.lock.json"),
        )
        .expect("contract-free delivery must not read a missing lock");
        assert!(android_loopback_base_urls(&config_value).is_empty());
    }

    #[test]
    fn verified_delivery_preserves_projected_request_bodies_on_every_target() {
        let corpus =
            Path::new(env!("CARGO_MANIFEST_DIR")).join("../../axiom-ui-host/qualification/corpus");
        let source = std::fs::read_to_string(corpus.join("dashboard.acore")).unwrap();
        let lock_path = corpus.join("axiom.ui.lock.json");
        let lock = axiom_lib::ui_contract::read_lock(&lock_path).unwrap();
        for target in [UiTarget::Web, UiTarget::Ios, UiTarget::Android] {
            let compilation = compile_ui_source(
                &source,
                &UiCompileOptions {
                    target,
                    lock_path: lock_path.clone(),
                    asset_root: None,
                },
            );
            assert!(compilation.is_valid(), "{:?}", compilation.diagnostics);
            let config = build_verified_runtime_config_value(&compilation, &lock_path).unwrap();
            let operations = config["contracts"][0]["operations"].as_array().unwrap();
            for surface in &lock.contracts["tasks"].operations {
                let delivered = operations
                    .iter()
                    .find(|op| op["name"] == surface.name)
                    .unwrap();
                assert_eq!(
                    delivered["requestProjection"],
                    serde_json::json!(surface.request_projection)
                );
            }
            let update = operations
                .iter()
                .find(|op| op["name"] == "update_task")
                .unwrap();
            assert_eq!(update["requestProjection"], "taskUpdate");
            assert_eq!(update["schema"]["request"]["completed"]["source"], "body");
            let build = compilation.virtual_build.unwrap();
            assert!(build.files["virtual/axiom-facade.ts"]
                .content
                .contains("requestProjection: \"taskUpdate\""));
        }
    }

    #[test]
    fn relative_optional_lock_watches_the_current_directory() {
        assert_eq!(
            nonempty_parent(Path::new("axiom.ui.lock.json")),
            Path::new(".")
        );
    }

    #[test]
    fn imported_stylesheets_are_declared_live_reload_inputs() {
        let project = std::env::temp_dir().join(format!(
            "axiom-ui-style-watch-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(project.join("styles")).unwrap();
        let stylesheet = project.join("styles/card.acss");
        std::fs::write(&stylesheet, ".card { color: #17201c }\n").unwrap();
        let source = r#"module watcher.test.ui
styles { @import "styles/card.acss" }
app Watcher { route "/" => Home }
page Home { view { Page { Text("Watched", class: "card") } } }
"#;
        let mut session = UiDevelopmentSession::new(UiCompileOptions {
            target: UiTarget::Web,
            lock_path: project.join("unused.lock"),
            asset_root: Some(project.clone()),
        });
        let initial = session.apply_source(source);
        assert!(matches!(initial.outcome, HotReloadOutcome::InitialLoad));
        assert!(declared_ui_input_path(&session, &project, &stylesheet));
        assert!(!declared_ui_input_path(
            &session,
            &project,
            &project.join("styles/undeclared.acss")
        ));
        std::fs::remove_dir_all(project).unwrap();
    }

    #[test]
    fn imported_acore_modules_are_declared_live_reload_inputs() {
        let project = std::env::temp_dir().join(format!(
            "axiom-ui-module-watch-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(project.join("components")).unwrap();
        let entry = project.join("main.acore");
        let component = project.join("components/card.acore");
        let source = r#"module watcher.modules.ui
use component Card from "./components/card.acore"
app Watcher { route "/" => Home }
page Home { view { Page { Card() } } }
"#;
        std::fs::write(&entry, source).unwrap();
        std::fs::write(
            &component,
            "module watcher.modules.card\ncomponent Card() { view { Text(\"Watched\") } }\n",
        )
        .unwrap();
        let mut session = UiDevelopmentSession::new_for_source(
            UiCompileOptions {
                target: UiTarget::Web,
                lock_path: project.join("unused.lock"),
                asset_root: Some(project.clone()),
            },
            entry,
        );
        let initial = session.apply_source(source);
        assert!(matches!(initial.outcome, HotReloadOutcome::InitialLoad));
        assert!(declared_ui_input_path(&session, &project, &component));
        assert!(!declared_ui_input_path(
            &session,
            &project,
            &project.join("components/unrelated.acore")
        ));
        std::fs::remove_dir_all(project).unwrap();
    }

    #[test]
    fn debug_environment_values_are_explicit() {
        for enabled in ["1", "true", "TRUE", "yes", "on"] {
            assert!(ui_debug_value(enabled));
        }
        for disabled in ["", "0", "false", "debug"] {
            assert!(!ui_debug_value(disabled));
        }
    }

    #[test]
    fn native_build_workspaces_are_isolated_by_target_and_process() {
        let root = Path::new("/opaque/ui-cache");
        let ios = ui_build_workspace(root, "same-graph", UiTarget::Ios, 10);
        let android = ui_build_workspace(root, "same-graph", UiTarget::Android, 11);
        assert_ne!(ios, android);
        assert_eq!(ios, root.join("builds/same-graph/ios-10"));
        assert_eq!(android, root.join("builds/same-graph/android-11"));
    }

    #[test]
    fn application_archives_are_byte_reproducible_and_ordered() {
        let directory = std::env::temp_dir().join(format!(
            "axiom-app-artifact-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&directory).unwrap();
        let files = BTreeMap::from([
            ("manifest.json".to_string(), b"{}\n".to_vec()),
            ("payload/main.lynx.bundle".to_string(), b"bundle".to_vec()),
        ]);
        let first = directory.join("first.axiomapp");
        let second = directory.join("second.axiomapp");
        write_deterministic_zip(&first, &files).unwrap();
        write_deterministic_zip(&second, &files).unwrap();
        assert_eq!(
            std::fs::read(&first).unwrap(),
            std::fs::read(&second).unwrap()
        );
        let archive_file = std::fs::File::open(&first).unwrap();
        let mut archive = zip::ZipArchive::new(archive_file).unwrap();
        assert_eq!(archive.by_index(0).unwrap().name(), "manifest.json");
        assert_eq!(
            archive.by_index(1).unwrap().name(),
            "payload/main.lynx.bundle"
        );
        std::fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn web_application_assembly_contains_a_static_host_runtime_and_model() {
        let directory = std::env::temp_dir().join(format!(
            "axiom-web-artifact-test-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let host_root = directory.join("host");
        std::fs::create_dir_all(&host_root).unwrap();
        let host_files = BTreeMap::from([
            ("index.html".to_string(), b"<main id=app></main>".to_vec()),
            ("host.css".to_string(), b"body{}".to_vec()),
            ("host.js".to_string(), b"// static host".to_vec()),
            ("acore-pure.js".to_string(), b"export {}".to_vec()),
            ("acore-schema.js".to_string(), b"export {}".to_vec()),
            ("acore-observation.js".to_string(), b"export {}".to_vec()),
            ("acore-dom.js".to_string(), b"export {}".to_vec()),
            ("acore-reactive.js".to_string(), b"export {}".to_vec()),
            ("acore-contracts.js".to_string(), b"export {}".to_vec()),
            ("acore-presentation.js".to_string(), b"export {}".to_vec()),
            ("acore-environment.js".to_string(), b"export {}".to_vec()),
            ("acore-components.js".to_string(), b"export {}".to_vec()),
            ("acore-application.js".to_string(), b"export {}".to_vec()),
            (
                "frontend-contract-delegation.js".to_string(),
                b"export {}".to_vec(),
            ),
            ("foreign-island.js".to_string(), b"export {}".to_vec()),
            (
                "axiom-extension-browser-kernel.mjs".to_string(),
                b"export {}".to_vec(),
            ),
            ("axiom-extension-worker.mjs".to_string(), b"void 0".to_vec()),
            ("wasm-policy.mjs".to_string(), b"export {}".to_vec()),
            ("axiom_runtime.js".to_string(), b"// wasm glue".to_vec()),
            ("axiom_runtime_bg.wasm".to_string(), b"\0asm".to_vec()),
        ]);
        let host_archive = host_root.join("axiom-ui-host-web-browser.zip");
        write_deterministic_zip(&host_archive, &host_files).unwrap();
        let host = UiHostInstallation {
            format: "axiom-ui-host/v1".to_string(),
            target: "web".to_string(),
            host_root,
            artifact: Some(UiHostArtifact {
                version: WEB_HOST_PROTOCOL_MINIMUM.to_string(),
                variant: "browser".to_string(),
                file: "axiom-ui-host-web-browser.zip".to_string(),
                sha256: sha256_file(&host_archive).unwrap(),
            }),
            delivery_adapter_ready: true,
            toolchain: None,
            compatibility: None,
        };
        let source = directory.join("main.acore");
        std::fs::write(&source, STARTER_SOURCE).unwrap();
        let lock = directory.join("missing-lock.json");
        let compilation = compile_ui_source(
            STARTER_SOURCE,
            &UiCompileOptions {
                target: UiTarget::Web,
                lock_path: lock.clone(),
                asset_root: Some(directory.clone()),
            },
        );
        let output = directory.join("app.axiomapp");
        assemble_application_artifact(
            &source,
            &lock,
            UiTarget::Web,
            &compilation,
            &host,
            &output,
            false,
        )
        .unwrap();

        let mut archive = zip::ZipArchive::new(std::fs::File::open(&output).unwrap()).unwrap();
        for required in [
            "manifest.json",
            "provenance.json",
            "checksums.sha256",
            "runtime/config.json",
            "reports/capabilities.json",
            "reports/frontend-support.json",
            "index.html",
            "host.js",
            "acore-schema.js",
            "acore-pure.js",
            "acore-dom.js",
            "acore-observation.js",
            "acore-reactive.js",
            "acore-components.js",
            "acore-contracts.js",
            "acore-presentation.js",
            "acore-environment.js",
            "acore-application.js",
            "frontend-contract-delegation.js",
            "foreign-island.js",
            "axiom-extension-browser-kernel.mjs",
            "axiom-extension-worker.mjs",
            "wasm-policy.mjs",
            "axiom_runtime_bg.wasm",
            "__axiom/app.json",
        ] {
            archive
                .by_name(required)
                .unwrap_or_else(|_| panic!("missing {required}"));
        }
        let mut model = String::new();
        std::io::Read::read_to_string(
            &mut archive.by_name("__axiom/app.json").unwrap(),
            &mut model,
        )
        .unwrap();
        let model: serde_json::Value = serde_json::from_str(&model).unwrap();
        assert_eq!(model["format"], "axiom-web-application/v1");
        assert_eq!(model["hotReload"], false);
        let mut provenance = String::new();
        std::io::Read::read_to_string(
            &mut archive.by_name("provenance.json").unwrap(),
            &mut provenance,
        )
        .unwrap();
        let provenance: serde_json::Value = serde_json::from_str(&provenance).unwrap();
        assert_eq!(
            provenance["frontendProfile"]["registrySha256"],
            PHASE2_CAPABILITY_REGISTRY_SHA256
        );
        assert_eq!(
            provenance["frontendProfile"]["componentPackage"]["version"],
            LYNX_UI_VERSION
        );
        std::fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn application_artifact_names_are_portable() {
        assert_eq!(
            sanitize_artifact_name("Example.Tasks UI"),
            "example-tasks-ui"
        );
        assert_eq!(sanitize_artifact_name("..."), "app");
    }

    #[test]
    fn native_diagnostics_parse_as_versioned_records() {
        let envelope: NativeUiDiagnosticEnvelope = serde_json::from_str(
            r#"{"format":"axiom-ui-host-diagnostics/v1","diagnostics":[{"id":2,"sequence":7,"graphRevision":"graph","severity":"error","code":"LYNX_102","message":"layout failed"}]}"#,
        )
        .expect("parse host diagnostic");
        assert_eq!(envelope.format, "axiom-ui-host-diagnostics/v1");
        let diagnostic = &envelope.diagnostics[0];
        assert_eq!(diagnostic.code, "LYNX_102");
        assert!(diagnostic.suggestion.is_empty());
    }

    #[test]
    fn adb_remote_shell_script_is_passed_as_one_argument() {
        assert_eq!(
            quote_remote_shell_argument("mkdir -p files/axiom-ui-host"),
            "'mkdir -p files/axiom-ui-host'"
        );
        assert_eq!(
            quote_remote_shell_argument("printf '%s' value"),
            "'printf '\"'\"'%s'\"'\"' value'"
        );
    }

    #[test]
    fn duplicate_graph_revisions_are_not_delivered_twice() {
        let mut observed = "first".to_string();
        assert!(!observe_graph_revision(&mut observed, "first"));
        assert_eq!(observed, "first");
        assert!(observe_graph_revision(&mut observed, "second"));
        assert_eq!(observed, "second");
        assert!(!observe_graph_revision(&mut observed, "second"));
    }

    #[test]
    fn native_delivery_sequence_advances_across_cli_sessions() {
        let directory = std::env::temp_dir().join(format!(
            "axiom-ui-delivery-sequence-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .expect("clock after epoch")
                .as_nanos()
        ));
        std::fs::create_dir_all(&directory).expect("create temporary support directory");
        std::fs::write(
            directory.join("axiom.app.ack.json"),
            r#"{"format":"axiom-ui-host-ack/v2","sequence":41,"graphRevision":"same","status":"applied_state_reset"}"#,
        )
        .expect("write acknowledgement");
        assert_eq!(next_ios_delivery_sequence(&directory, 1), 42);
        std::fs::remove_dir_all(directory).expect("remove temporary support directory");
    }

    #[test]
    fn only_signed_simulator_releases_are_delivery_capable() {
        let host = UiHostInstallation {
            format: "axiom-ui-host/v1".to_string(),
            target: "ios".to_string(),
            host_root: PathBuf::from("/opaque/cache"),
            artifact: Some(UiHostArtifact {
                version: IOS_HOST_PROTOCOL_MINIMUM.to_string(),
                variant: "simulator".to_string(),
                file: "axiom-ui-host-ios-simulator.app.zip".to_string(),
                sha256: "a".repeat(64),
            }),
            delivery_adapter_ready: true,
            toolchain: None,
            compatibility: None,
        };
        assert!(host_supports_delivery(&host));
        let mut old = host.clone();
        old.artifact.as_mut().unwrap().version = "0.1.0".to_string();
        assert!(!host_supports_delivery(&old));
    }

    #[test]
    fn only_signed_android_emulator_development_releases_are_delivery_capable() {
        let host = UiHostInstallation {
            format: "axiom-ui-host/v1".to_string(),
            target: "android".to_string(),
            host_root: PathBuf::from("/opaque/cache"),
            artifact: Some(UiHostArtifact {
                version: ANDROID_HOST_PROTOCOL_MINIMUM.to_string(),
                variant: "emulator".to_string(),
                file: "axiom-ui-host-android-emulator.apk".to_string(),
                sha256: "a".repeat(64),
            }),
            delivery_adapter_ready: true,
            toolchain: None,
            compatibility: None,
        };
        assert!(host_supports_delivery(&host));
        let mut device = host.clone();
        device.artifact.as_mut().unwrap().variant = "device".to_string();
        assert!(
            !host_supports_delivery(&device),
            "a device APK cannot silently receive adb run-as development transport"
        );
        let mut old = host;
        old.artifact.as_mut().unwrap().version = "0.3.0".to_string();
        assert!(!host_supports_delivery(&old));
    }

    #[test]
    fn delivery_plan_never_promises_state_preservation_for_a_reset_or_rejection() {
        let initial = HotReloadEvent {
            sequence: 1,
            graph_revision: "first".to_string(),
            outcome: HotReloadOutcome::InitialLoad,
            changed_semantic_ids: Vec::new(),
            diagnostics: Vec::new(),
        };
        assert_eq!(
            native_delivery_plan(&initial, true),
            (
                IosDeliveryMode::StateResetTemplate,
                Some("initial native template load".to_string())
            )
        );
        let patch = HotReloadEvent {
            outcome: HotReloadOutcome::AppliedStatePreserved,
            ..initial.clone()
        };
        assert_eq!(
            native_delivery_plan(&patch, false),
            (IosDeliveryMode::StatePreservingPatch, None)
        );
        assert_eq!(
            native_delivery_plan(&patch, true),
            (
                IosDeliveryMode::StateResetTemplate,
                Some(
                    "native runtime configuration or host changed; explicit state reset required"
                        .to_string()
                )
            )
        );
        let reset = HotReloadEvent {
            outcome: HotReloadOutcome::AppliedStateReset {
                reason: "view shape changed".to_string(),
            },
            ..initial
        };
        assert_eq!(
            native_delivery_plan(&reset, false),
            (
                IosDeliveryMode::StateResetTemplate,
                Some("view shape changed".to_string())
            )
        );
    }

    #[test]
    fn native_acknowledgement_binds_sequence_and_reports_actual_state_result() {
        let reset = serde_json::json!({
            "format": "axiom-ui-host-ack/v2",
            "sequence": 7,
            "graphRevision": "graph-b",
            "status": "applied_state_reset",
            "reason": "declared local asset changed",
        });
        assert_eq!(
            parse_ios_acknowledgement(&reset, 7, "graph-b").unwrap(),
            Some(IosDeliveryAcknowledgement::AppliedStateReset {
                reason: "declared local asset changed".to_string(),
            })
        );
        assert_eq!(
            parse_ios_acknowledgement(&reset, 6, "graph-b").unwrap(),
            None,
            "a stale acknowledgement must not satisfy a newer delivery"
        );
        let rejected = serde_json::json!({
            "format": "axiom-ui-host-ack/v2",
            "sequence": 7,
            "graphRevision": "graph-b",
            "status": "rejected_last_good",
            "reason": "unsupported mode",
        });
        assert!(parse_ios_acknowledgement(&rejected, 7, "graph-b")
            .expect_err("last-good rejection must be actionable")
            .to_string()
            .contains("AXIOM_UI_HOST_REJECTED_LAST_GOOD"));
        let failed = serde_json::json!({
            "format": "axiom-ui-host-ack/v2", "sequence": 7,
            "graphRevision": "graph-b", "status": "failed_reload",
            "reason": "replacement realm did not restore",
        });
        let error = parse_ios_acknowledgement(&failed, 7, "graph-b")
            .expect_err("a failed handoff must not claim the last good realm survived")
            .to_string();
        assert!(error.contains("AXIOM_UI_HOST_RELOAD_FAILED"));
        assert!(!error.contains("retained its prior bundle"));
        assert_eq!(
            acknowledged_native_graph(&reset),
            Some("graph-b".to_string())
        );
        assert_eq!(acknowledged_native_graph(&rejected), None);
        assert_eq!(acknowledged_native_graph(&failed), None);
    }

    #[test]
    fn selects_the_only_target_asset_without_prompting() {
        let manifest = manifest(vec![asset(
            "ios",
            "simulator",
            "axiom-ui-host-ios-simulator.app.zip",
        )]);
        let selected =
            select_release_asset(&manifest, UiTarget::Ios, None, true).expect("select asset");
        assert_eq!(selected.variant, "simulator");
    }

    #[test]
    fn selects_signed_web_browser_release() {
        let manifest = manifest(vec![asset(
            "web",
            "browser",
            "axiom-ui-host-web-browser.zip",
        )]);
        let selected =
            select_release_asset(&manifest, UiTarget::Web, None, true).expect("select web asset");
        assert_eq!(selected.variant, "browser");

        let host = UiHostInstallation {
            format: "axiom-ui-host/v1".to_string(),
            target: "web".to_string(),
            host_root: PathBuf::from("/verified-host"),
            artifact: Some(UiHostArtifact {
                version: WEB_HOST_PROTOCOL_MINIMUM.to_string(),
                variant: "browser".to_string(),
                file: selected.file.clone(),
                sha256: selected.sha256.clone(),
            }),
            delivery_adapter_ready: true,
            toolchain: None,
            compatibility: None,
        };
        assert!(host_supports_delivery(&host));
    }

    #[test]
    fn packaged_web_model_disables_the_development_event_stream() {
        let directory = std::env::temp_dir().join(format!(
            "axiom-web-model-test-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .expect("clock after epoch")
                .as_nanos()
        ));
        std::fs::create_dir_all(&directory).unwrap();
        let lock = directory.join("missing-lock.json");
        let compilation = compile_ui_source(
            STARTER_SOURCE,
            &UiCompileOptions {
                target: UiTarget::Web,
                lock_path: lock.clone(),
                asset_root: Some(directory.clone()),
            },
        );
        assert!(compilation.is_valid(), "{:?}", compilation.diagnostics);
        let development: serde_json::Value =
            serde_json::from_slice(&web_model(&compilation, &lock, true).unwrap()).unwrap();
        let packaged: serde_json::Value =
            serde_json::from_slice(&web_model(&compilation, &lock, false).unwrap()).unwrap();
        assert_eq!(development["format"], "axiom-web-development/v1");
        assert_eq!(development["hotReload"], true);
        assert!(development["stylesheet"]
            .as_str()
            .expect("development stylesheet")
            .contains("axiom-motion-root"));
        assert_eq!(packaged["format"], "axiom-web-application/v1");
        assert_eq!(packaged["hotReload"], false);
        assert_eq!(packaged["stylesheet"], development["stylesheet"]);
        std::fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn rejects_ambiguous_noninteractive_release() {
        let manifest = manifest(vec![
            asset("ios", "simulator", "axiom-ui-host-ios-simulator.app.zip"),
            asset("ios", "device", "axiom-ui-host-ios-device.app.zip"),
        ]);
        let error = select_release_asset(&manifest, UiTarget::Ios, None, true)
            .expect_err("must require an explicit variant");
        assert!(error.to_string().contains("multiple ios variants"));
    }

    #[test]
    fn rejects_unsafe_release_asset_name() {
        let manifest = manifest(vec![asset("ios", "simulator", "../host.zip")]);
        let error = select_release_asset(&manifest, UiTarget::Ios, None, true)
            .expect_err("unsafe name must fail");
        assert!(error.to_string().contains("unsafe ios asset entry"));
    }

    #[test]
    fn missing_source_lists_sibling_acore_files() {
        let directory = std::env::temp_dir().join(format!(
            "axiom-ui-source-test-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .expect("clock after epoch")
                .as_nanos()
        ));
        std::fs::create_dir_all(&directory).expect("temporary directory");
        std::fs::write(directory.join("main.acore"), "module app.ui").expect("write source");
        let error =
            read_ui_source(&directory.join("app.acore")).expect_err("missing source must fail");
        assert!(error.to_string().contains("main.acore"));
        std::fs::remove_dir_all(directory).expect("remove temporary directory");
    }

    #[test]
    fn declared_assets_are_embedded_only_when_their_digest_matches() {
        let directory = std::env::temp_dir().join(format!(
            "axiom-ui-asset-test-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let source_root = directory.join("source");
        let project = directory.join("opaque-project");
        std::fs::create_dir_all(source_root.join("images")).unwrap();
        let bytes = b"fixture-image";
        std::fs::write(source_root.join("images/logo.png"), bytes).unwrap();
        let digest = sha256_bytes(bytes);
        let manifest = format!(r#"[{{"path":"images/logo.png","sha256":"{digest}"}}]"#);
        let file = axiom_ui::VirtualFile {
            path: "virtual/axiom-assets.json".to_string(),
            content: manifest,
            sha256: "unused".to_string(),
            read_only: true,
        };
        let page = axiom_ui::VirtualFile {
            path: "virtual/Home.tsx".to_string(),
            content: "export const page = <image src=\"./assets/images/logo.png\" placeholder=\"./assets/images/logo.png\" auto-size={true} />;\n"
                .to_string(),
            sha256: "unused".to_string(),
            read_only: true,
        };
        let build = VirtualReactLynxBuild {
            format: "test".to_string(),
            graph_revision: "test".to_string(),
            files: std::collections::BTreeMap::from([
                (file.path.clone(), file),
                (page.path.clone(), page.clone()),
            ]),
            source_map: vec![],
        };
        std::fs::create_dir_all(project.join("virtual")).unwrap();
        std::fs::write(project.join(&page.path), &page.content).unwrap();
        embed_declared_assets(&build, &source_root, &project).unwrap();
        let embedded = std::fs::read_to_string(project.join(&page.path)).unwrap();
        assert!(embedded.contains(&format!(
            "src=\"data:image/png;base64,{}\"",
            BASE64.encode(bytes)
        )));
        assert!(embedded.contains(&format!(
            "placeholder=\"data:image/png;base64,{}\"",
            BASE64.encode(bytes)
        )));
        assert!(!embedded.contains("./assets/images/logo.png"));
        std::fs::write(source_root.join("images/logo.png"), b"changed").unwrap();
        let error = embed_declared_assets(&build, &source_root, &project)
            .expect_err("changed input must be rejected");
        assert!(error.to_string().contains("AXIOM_UI_ASSET_CHANGED"));
        std::fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn declared_svg_assets_are_embedded_for_native_delivery() {
        let directory = std::env::temp_dir().join(format!(
            "axiom-ui-svg-asset-test-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let source_root = directory.join("source");
        let project = directory.join("opaque-project");
        std::fs::create_dir_all(source_root.join("images")).unwrap();
        let bytes = br#"<svg xmlns="http://www.w3.org/2000/svg"><path d="M0 0h1v1z"/></svg>"#;
        std::fs::write(source_root.join("images/mark.svg"), bytes).unwrap();
        let manifest = format!(
            r#"[{{"path":"images/mark.svg","sha256":"{}"}}]"#,
            sha256_bytes(bytes)
        );
        let asset_manifest = axiom_ui::VirtualFile {
            path: "virtual/axiom-assets.json".to_string(),
            content: manifest,
            sha256: "unused".to_string(),
            read_only: true,
        };
        let page = axiom_ui::VirtualFile {
            path: "virtual/Home.tsx".to_string(),
            content: "export const page = <image src=\"./assets/images/mark.svg\" />;\n"
                .to_string(),
            sha256: "unused".to_string(),
            read_only: true,
        };
        let build = VirtualReactLynxBuild {
            format: "test".to_string(),
            graph_revision: "test".to_string(),
            files: std::collections::BTreeMap::from([
                (asset_manifest.path.clone(), asset_manifest),
                (page.path.clone(), page.clone()),
            ]),
            source_map: vec![],
        };
        std::fs::create_dir_all(project.join("virtual")).unwrap();
        std::fs::write(project.join(&page.path), &page.content).unwrap();

        embed_declared_assets(&build, &source_root, &project).unwrap();

        let embedded = std::fs::read_to_string(project.join(&page.path)).unwrap();
        assert!(embedded.contains(&format!(
            "content={{{}}}",
            serde_json::to_string(std::str::from_utf8(bytes).unwrap()).unwrap()
        )));
        assert!(!embedded.contains("src=\"./assets/images/mark.svg\""));
        std::fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn rspack_node_version_gate_matches_supported_runtimes() {
        assert!(!rspack_supports_node_version("v18.19.1"));
        assert!(!rspack_supports_node_version("20.18.9"));
        assert!(rspack_supports_node_version("v20.19.0"));
        assert!(!rspack_supports_node_version("v22.11.0"));
        assert!(rspack_supports_node_version("v22.12.0"));
        assert!(rspack_supports_node_version("v26.3.0"));
        assert!(!rspack_supports_node_version("not-a-version"));
    }
}
