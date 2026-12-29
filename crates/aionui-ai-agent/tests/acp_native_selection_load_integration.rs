//! Exercise Host selector reconciliation over stdio with a synthetic ACP peer and SQLite.

#![cfg(unix)]

use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use aionui_ai_agent::factory::acp_assembler::{WorkspaceInfo, assemble_acp_params};
use aionui_ai_agent::manager::acp::{AcpAgentManager, AcpSessionEvent};
use aionui_ai_agent::registry::AgentRegistry;
use aionui_ai_agent::types::SendMessageData;
use aionui_ai_agent::{
    AcpBuildExtra, AcpError, AcpSessionSyncService, AcpSkillManager, AgentError, AgentInstance, AgentSendError,
};
use aionui_api_types::{AelixProfileRef, AgentErrorCode, ConfigOptionConfirmation};
use aionui_common::CommandSpec;
use aionui_db::{
    AelixPreludeChange, CreateAcpSessionParams, IAcpSessionRepository, SqliteAcpSessionRepository,
    SqliteAgentMetadataRepository, init_database_memory,
};

const PEER: &str = r#"
import json
import sys

agent_name, trace, load_surface = sys.argv[1:]
selections = {'model': 'fixture/two', 'thinking_level': 'high'}

def options():
    return [
        {'id': key, 'name': key, 'category': category, 'type': 'select',
         'currentValue': selections[key],
         'options': [{'value': value, 'name': value} for value in choices]}
        for key, category, choices in (
            ('model', 'model', ('fixture/one', 'fixture/two')),
            ('thinking_level', 'thought_level', ('low', 'high')),
        )
    ]

def notification(sid, update):
    print(json.dumps({'jsonrpc': '2.0', 'method': 'session/update',
                      'params': {'sessionId': sid, 'update': update}}), flush=True)

def replay(entry, sequence, text, kind='user_message_chunk', part=0):
    return {'sessionUpdate': kind, 'content': {'type': 'text', 'text': text},
            '_meta': {'aelix/transcript': {'source': 'replay', 'nativeSessionId': 'native', 'entryId': entry,
                                          'parentEntryId': None, 'sequence': sequence,
                                          'role': 'user' if kind == 'user_message_chunk' else 'assistant',
                                          'part': part}}}

def launched(entry, sequence, part):
    """A card whose child still ran when its worker ended, and the calls of that child."""
    card = {**replay(entry, sequence, '', 'agent_message_chunk', part), 'sessionUpdate': 'tool_call',
            'toolCallId': 'call', 'title': 'agent', 'status': 'completed'}
    del card['content']
    last = {'id': 'child', 'epoch': 'earlier', 'seq': 8, 'event': 'text'}
    card['_meta'] = {**card['_meta'], 'aelix/child': last, 'aelix/subagents': {
        'version': 1, 'children': [{'id': 'child', 'state': 'running', 'end': None, 'currentTool': 'read'}]}}
    calls = [{'sessionUpdate': kind, 'toolCallId': 'child:read', 'title': 'read', 'status': status,
              '_meta': {'parentToolCallId': 'call', 'aelix/child': last, 'aelix/transcript': {
                  'source': 'adapter', 'bindingId': 'history', 'eventId': f'history:{sequence}', 'sequence': sequence}}}
             for sequence, (kind, status) in enumerate([('tool_call', 'in_progress'), ('tool_call_update', 'completed')], 1)]
    return [card, *calls]

for line in sys.stdin:
    request = json.loads(line)
    if 'id' not in request:
        continue
    method = request['method']
    params = request.get('params', {})
    entry = method
    response = {'jsonrpc': '2.0', 'id': request['id']}
    refusal_data = None
    if method == 'initialize':
        response['result'] = {
            'protocolVersion': 1, 'agentInfo': {'name': agent_name, 'version': '0.0.0'},
            'agentCapabilities': {'loadSession': not load_surface.endswith('no-load')}, 'authMethods': [],
        }
        if load_surface.startswith('transcript-'):
            assert params['clientCapabilities']['_meta']['aelix/transcript'] == {'version': 1, 'pages': 1}
            response['result']['agentCapabilities']['_meta'] = {'aelix/transcript': {'version': 1}}
        if load_surface == 'media-wire':
            response['result']['agentCapabilities']['promptCapabilities'] = {'image': True}
        if load_surface.endswith('instructions'):
            response['result']['agentCapabilities']['_meta'] = {'aelix/sessionInstructions': {'version': 1}}
        if load_surface.startswith('profile'):
            response['result']['agentCapabilities']['_meta'] = {'aelix/sessionProfile': {'version': 1}}
        if load_surface == 'fork-instructions':
            response['result']['agentCapabilities']['sessionCapabilities'] = {
                'fork': {'_meta': {'aelix/expectedHead': 1}}}
        if load_surface == 'fork-recovery':
            response['result']['agentCapabilities']['sessionCapabilities'] = {'fork': {}}
        if load_surface.startswith('fork-point'):
            offered = {'aelix/expectedHead': 1, 'aelix/forkPoint': int(load_surface != 'fork-point-unsupported')}
            response['result']['agentCapabilities']['sessionCapabilities'] = {'fork': {'_meta': offered}}
    elif method == 'session/fork' and load_surface.startswith('fork-point'):
        entry += ' ' + json.dumps(params['_meta'], sort_keys=True)
        response['result'] = {'sessionId': 'forked-session', 'configOptions': options()}
        if load_surface == 'fork-point-refused':
            del response['result']
            response['error'] = {'code': -33003, 'message': 'fixture', 'data': {'kind': 'fork_point_unavailable'}}
    elif method == 'session/fork':
        response['result'] = {'sessionId': 'forked-session', 'configOptions': options()}
    elif method == 'session/new':
        resumed = params.get('_meta', {}).get('claudeCode', {}).get('options', {}).get('resume')
        session_id = 'replacement-session' if resumed == 'selector-session' else 'selector-session'
        response['result'] = {'sessionId': session_id, 'configOptions': options()}
        if load_surface.startswith('transcript-'):
            response['result']['_meta'] = {'aelix/transcriptCapability': {'version': 1}}
    elif method == 'session/load' and params['sessionId'] == 'selector-session':
        response['result'] = {'configOptions': options()}
        if load_surface.startswith('transcript-'):
            sid = params['sessionId']
            if load_surface == 'transcript-file':
                with open(trace + '.replay.json') as source:
                    rows = json.load(source)
                for sequence, (kind, text) in enumerate(rows, 1):
                    notification(sid, replay(str(sequence), sequence, text, kind))
                marker = {'version': 1, 'nativeSessionId': 'native', 'leafId': str(len(rows)),
                          'totalMessages': len(rows), 'totalFrames': len(rows), 'recovered': False}
            elif load_surface == 'transcript-after-hidden':
                notification(sid, replay('hidden-live', 1, 'Hidden input'))
                notification(sid, replay('cli-input', 2, 'From CLI'))
                notification(sid, replay('cli-answer', 3, 'CLI reply', 'agent_message_chunk'))
                marker = {'version': 1, 'nativeSessionId': 'native', 'leafId': 'cli-answer',
                          'totalMessages': 3, 'totalFrames': 3, 'recovered': False}
            elif load_surface == 'transcript-pages':
                notification(sid, replay('five', 5, 'Newest'))
                marker = {'version': 1, 'nativeSessionId': 'native', 'leafId': 'five', 'firstSequence': 5,
                          'totalMessages': 5, 'totalFrames': 1, 'recovered': False}
            else:
                notification(sid, replay('one', 1, 'From CLI'))
                marker = {'version': 1, 'nativeSessionId': 'native', 'leafId': 'one',
                          'totalMessages': 2 if load_surface == 'transcript-partial' else 1,
                          'recovered': load_surface == 'transcript-recovered'}
                if load_surface == 'transcript-untagged-display':
                    notification(sid, {'sessionUpdate': 'user_message_chunk', 'content': {'type': 'text', 'text': 'tail'}})
                if load_surface in ('transcript-count-ok', 'transcript-count-extra'):
                    notification(sid, replay('one', 1, ' tail', part=1))
                if load_surface in ('transcript-count-ok', 'transcript-missing-final-part'):
                    marker['totalFrames'] = 2
                if load_surface == 'transcript-count-extra':
                    marker['totalFrames'] = 1
            meta = {}
            if load_surface != 'transcript-no-session-capability':
                meta['aelix/transcriptCapability'] = {'version': 1}
            if load_surface != 'transcript-no-marker':
                meta['aelix/transcript'] = marker
            response['result']['_meta'] = meta
            if load_surface == 'transcript-unavailable':
                del response['result']
                response['error'] = {'code': -32603, 'message': 'Native session history is unavailable',
                                     'data': {'kind': 'native_history_unavailable'}}
        if load_surface == 'legacy':
            model, *remaining = response['result']['configOptions']
            response['result']['configOptions'] = remaining
            response['result']['models'] = {
                'currentModelId': model['currentValue'],
                'availableModels': [{'modelId': item['value'], 'name': item['name']} for item in model['options']],
            }
    elif method == 'session/load':
        response['error'] = {'code': -32002, 'message': 'Session not found'}
    elif method == '_aelix/transcript/page':
        entry += ' ' + params['beforeEntryId']
        first, updates = {
            'five': (3, [replay('three', 3, 'Third'), replay('four', 4, 'Fourth', 'agent_message_chunk'),
                         *launched('four', 4, 1)]),
            # An earlier release sent the rules in front of the first prompt.
            'three': (1, [replay('one', 1, '[Assistant Rules]\nFixture conversation rules\n[/Assistant Rules]\n\nFirst'),
                          replay('two', 2, 'Second', 'agent_message_chunk')]),
            'gap': (1, [replay('one', 1, 'First'), replay('three', 3, 'Third')]),
            'endless': (3, [replay('endless', 3, 'Third')]),
            'untyped': (1, [{'sessionUpdate': 'unknown'}]),
        }.get(params['beforeEntryId'], (None, None))
        if updates is None:
            response['error'] = {'code': -32603, 'message': 'Native session history is unavailable',
                                 'data': {'kind': 'native_history_unavailable'}}
        else:
            response['result'] = {'version': 1, 'nativeSessionId': 'native', 'firstSequence': first,
                                  'recovered': False, 'updates': updates}
    elif method == 'session/set_config_option' and load_surface == 'fork-recovery' and params['sessionId'] == 'forked-session':
        entry += ' forked-session'
        response['error'] = {'code': -32001, 'message': 'Session not found'}
    elif method == 'session/set_config_option':
        key, value = params['configId'], params['value']
        entry += f' {key}={value}'
        selections[key] = value
        response['result'] = {'configOptions': options()}
    elif method == 'session/prompt' and params['sessionId'] in (
            'selector-session', 'replacement-session', 'forked-session'):
        if load_surface == 'media-wire':
            with open(trace + '.blocks', 'a') as output:
                output.write(json.dumps(params['prompt']) + '\n')
        text = params['prompt'][0]['text']
        entry += ' ' + json.dumps(text)
        body = text.splitlines()[-1]
        if body == 'Close after receiving prompt':
            with open(trace, 'a') as output:
                output.write(entry + '\n')
            sys.exit(0)
        if body in ('Report activity then reject', 'Report activity then busy',
                    'Report activity then require model'):
            print(json.dumps({'jsonrpc': '2.0', 'method': 'session/update', 'params': {
                'sessionId': params['sessionId'], 'update': {'sessionUpdate': 'agent_message_chunk',
                'content': {'type': 'text', 'text': 'Already started'}}}}), flush=True)
        if load_surface in ('transcript-hidden-failed', 'transcript-hidden-cancelled'):
            sid = params['sessionId']
            receipt = {'source': 'live', 'nativeSessionId': 'native', 'bindingId': 'binding', 'streamId': 'stream',
                     'role': 'user', 'status': 'stored', 'entryId': 'hidden-live', 'parentEntryId': None,
                     'sequence': 1, 'replaced': False}
            notification(sid, {'sessionUpdate': 'user_message_chunk', 'content': {'type': 'text', 'text': text},
                               '_meta': {'aelix/transcript': {**receipt, 'part': 0}}})
            print(json.dumps({'jsonrpc': '2.0', 'method': '_aelix/transcript/settled',
                              'params': {'sessionId': sid, **receipt}}), flush=True)
            notification(sid, {'sessionUpdate': 'agent_message_chunk', 'content': {'type': 'text', 'text': 'Partial'},
                               '_meta': {'aelix/transcript': {'source': 'live', 'nativeSessionId': 'native',
                                                              'bindingId': 'binding', 'streamId': 'assistant',
                                                              'role': 'assistant'}}})
            if load_surface == 'transcript-hidden-failed':
                response['error'] = {'code': -33002, 'message': 'Test post-dispatch failure',
                                     'data': {'kind': 'turn_failed_after_dispatch', 'retryable': False}}
            else:
                response['result'] = {'stopReason': 'cancelled'}
        elif body in ('Busy before work', 'Report activity then busy'):
            response['error'] = {'code': -32000, 'message': 'Session is busy'}
        elif body in ('Reject before work', 'Report activity then reject'):
            response['error'] = {'code': -32602, 'message': 'Fixture invalid params'}
        elif body == 'Fail after dispatch without activity':
            response['error'] = {'code': -33002, 'message': 'Fixture dispatched failure', 'data': {
                'kind': 'turn_failed_after_dispatch', 'retryable': False,
                'cause': {'kind': 'provider_auth', 'retryable': False}}}
        elif body == 'Report missing session with a vendor error':
            response['error'] = {'code': -33002, 'message': 'Vendor request failed', 'data': {
                'kind': 'turn_failed_after_dispatch', 'retryable': False,
                'error': 'Session not found: ' + params['sessionId']}}
        elif body in ('Choose a model first', 'Report activity then require model'):
            response['error'] = {'code': -32004, 'message': 'Fixture refusal', 'data': {
                'kind': 'model_selection_required', 'configId': 'model',
                'availableModels': 2, 'retryable': False}}
        elif body in ('Refuse with duplicate count', 'Refuse with object count'):
            count = ('0,"availableModels":2' if body == 'Refuse with duplicate count'
                     else '{"$serde_json::private::RawValue":"2"}')
            refusal_data = ('{"kind":"model_selection_required","configId":"model",'
                            '"availableModels":' + count + ',"retryable":false}')
            response['error'] = {'code': -32004, 'message': 'Fixture refusal', 'data': 'fixture raw data'}
        else:
            response['result'] = {'stopReason': 'end_turn'}
    else:
        response['error'] = {'code': -32601, 'message': f'Unexpected request: {method}'}
    if load_surface != 'no-catalog' and method in ('session/new', 'session/load') and 'result' in response:
        name_list = ['extension', 'compact', 'help', 'name', 'quit', 'example', 'skill:fixture']
        session_id = response['result'].get('sessionId', params.get('sessionId'))
        print(json.dumps({'jsonrpc': '2.0', 'method': 'session/update', 'params': {
            'sessionId': session_id, 'update': {'sessionUpdate': 'available_commands_update',
            'availableCommands': [{'name': name, 'description': name} for name in name_list]}}}), flush=True)
    with open(trace, 'a') as output:
        output.write(entry + '\n')
    if method in ('session/new', 'session/load', 'session/fork'):
        with open(trace + '.opens', 'a') as output:
            output.write(json.dumps([method, params.get('_meta')]) + '\n')
    frame = json.dumps(response)
    if refusal_data is not None:
        frame = frame.replace('"fixture raw data"', refusal_data)
    print(frame, flush=True)
"#;

const USER: &str = "selector-user";
const CONVERSATION: &str = "selector-conv";
const SESSION: &str = "selector-session";
const SAVED_WRITES: [&str; 2] = [
    "session/set_config_option model=fixture/one",
    "session/set_config_option thinking_level=low",
];

async fn open_session(
    directory: &Path,
    registry: &AgentRegistry,
    sync: &AcpSessionSyncService,
    agent_name: &str,
    trace_name: &str,
    load_surface: &str,
) -> AgentInstance {
    let (manager, domain_rx) = build_session(directory, registry, sync, agent_name, trace_name, load_surface).await;
    sync.attach(USER.into(), CONVERSATION.into(), domain_rx).await;
    manager.warmup_session().await.unwrap();
    AgentInstance::Acp(Arc::new(manager))
}

async fn build_session(
    directory: &Path,
    registry: &AgentRegistry,
    sync: &AcpSessionSyncService,
    agent_name: &str,
    trace_name: &str,
    load_surface: &str,
) -> (AcpAgentManager, tokio::sync::mpsc::Receiver<AcpSessionEvent>) {
    build_session_of(None, directory, registry, sync, agent_name, trace_name, load_surface).await
}

/// `team_permission_mode` makes it the session of a Team member.
async fn build_session_of(
    team_permission_mode: Option<&'static str>,
    directory: &Path,
    registry: &AgentRegistry,
    sync: &AcpSessionSyncService,
    agent_name: &str,
    trace_name: &str,
    load_surface: &str,
) -> (AcpAgentManager, tokio::sync::mpsc::Receiver<AcpSessionEvent>) {
    let mut metadata = registry.find_builtin_by_backend("gemini").await.unwrap();
    metadata.backend = None;
    metadata.handshake = Default::default();
    metadata.behavior_policy.session_load_via_meta_field = load_surface.ends_with("meta");
    let mut params = assemble_acp_params(
        CONVERSATION.into(),
        USER.into(),
        WorkspaceInfo {
            path: directory.to_string_lossy().into_owned(),
            is_custom: true,
        },
        metadata,
        CommandSpec {
            command: which::which("python3").expect("synthetic ACP integration test requires python3"),
            args: vec![
                directory.join("peer.py").to_string_lossy().into_owned(),
                agent_name.into(),
                directory.join(trace_name).to_string_lossy().into_owned(),
                load_surface.into(),
            ],
            env: vec![],
            cwd: None,
        },
        AcpBuildExtra {
            current_model_id: Some("fixture/one".into()),
            thought_level: Some("low".into()),
            preset_context: match load_surface {
                "no-rules" => None,
                "oversized-instructions" => Some(oversized_rules()),
                _ => Some("Fixture conversation rules".into()),
            },
            fork: load_surface.starts_with("fork-").then(|| aionui_api_types::ForkSpec {
                parent_conversation_id: "parent".into(),
                parent_message_id: "message".into(),
                parent_session_id: "parent-session".into(),
                last_turn_id: None,
                expected_native_head: match load_surface {
                    "fork-instructions" => Some("parent-turn".into()),
                    _ => load_surface.starts_with("fork-point").then(|| "entry".into()),
                },
                native_point: load_surface.starts_with("fork-point").then(|| {
                    aionui_api_types::NativeForkPoint::Entry {
                        native_session_id: "native".into(),
                        entry_id: "entry".into(),
                    }
                }),
            }),
            aelix_profile: load_surface.contains("profile").then(quiet_profile),
            ..Default::default()
        },
        vec![],
        sync.load_snapshot_state(USER, CONVERSATION).await,
        directory.to_path_buf(),
        false,
    )
    .await;
    params.team_permission_mode = team_permission_mode;
    let skills = Arc::new(aionui_extension::resolve_skill_paths(directory, directory));
    let (manager, domain_rx, _notifications) = AcpAgentManager::build(
        Arc::new(params),
        AcpSkillManager::new(skills),
        &registry.catalog_sender(),
    )
    .await
    .unwrap();
    let manager = manager.with_session_repository(sync.repo());
    if let Some(session_id) = sync.load_session_id(USER, CONVERSATION).await {
        manager.set_session_id(session_id).await;
    }
    (manager, domain_rx)
}

async fn assert_selections(
    instance: &AgentInstance,
    sync: &AcpSessionSyncService,
    model: &str,
    thought: &str,
    stored_model_option: Option<&str>,
) {
    let options = instance.get_config_options().await.unwrap().config_options;
    for (id, current) in [("model", model), ("thinking_level", thought)] {
        let option = options.iter().find(|option| option.id == id).unwrap();
        assert_eq!(option.current_value.as_deref(), Some(current), "{id}");
    }
    let model_info = instance.get_model().await.unwrap().model_info.unwrap();
    assert_eq!(model_info.current_model_id.as_deref(), Some(model));
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let snapshot = sync.load_snapshot_state(USER, CONVERSATION).await.unwrap();
            let selections = &snapshot.config_selections;
            if snapshot.current_model_id.as_ref().map(|value| value.as_str()) == Some(model)
                && selections
                    .iter()
                    .any(|(key, value)| key.as_str() == "thinking_level" && value.as_str() == thought)
            {
                let model_option = selections
                    .iter()
                    .find(|(key, _)| matches!(key.as_str(), "model" | "models"))
                    .map(|(_, value)| value.as_str());
                assert_eq!(model_option, stored_model_option, "stored model selector");
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("displayed model and thought selections must reach SQLite");
}

async fn setup() -> (tempfile::TempDir, Arc<AgentRegistry>, Arc<AcpSessionSyncService>) {
    let (temp, registry, sync, _) = setup_with_db().await;
    (temp, registry, sync)
}

async fn setup_with_db() -> (
    tempfile::TempDir,
    Arc<AgentRegistry>,
    Arc<AcpSessionSyncService>,
    aionui_db::Database,
) {
    let temp = tempfile::tempdir().unwrap();
    std::fs::write(temp.path().join("peer.py"), PEER).unwrap();
    let db = init_database_memory().await.unwrap();
    sqlx::query(
        "INSERT INTO users (id, user_type, username, password_hash, status, session_generation, created_at, updated_at) \
         VALUES (?1, 'local', ?1, 'hash', 'active', 0, 1, 1)",
    )
    .bind(USER)
    .execute(db.pool())
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO conversations (id, user_id, name, type, extra, status, pinned, created_at, updated_at) \
         VALUES (?1, ?2, 'Selectors', 'acp', '{}', 'pending', 0, 1, 1)",
    )
    .bind(CONVERSATION)
    .bind(USER)
    .execute(db.pool())
    .await
    .unwrap();
    let registry = AgentRegistry::new(Arc::new(SqliteAgentMetadataRepository::new(db.pool().clone())));
    registry.hydrate().await.unwrap();
    let metadata = registry.find_builtin_by_backend("gemini").await.unwrap();
    let repo = Arc::new(SqliteAcpSessionRepository::new(db.pool().clone()));
    repo.create(&CreateAcpSessionParams {
        user_id: USER,
        conversation_id: CONVERSATION,
        agent_source: "builtin",
        agent_id: &metadata.id,
    })
    .await
    .unwrap();
    let sync = AcpSessionSyncService::new(repo);
    (temp, registry, sync, db)
}

async fn check_load(agent_name: &str, expect_native: bool, load_surface: &str) {
    let (temp, registry, sync) = setup().await;
    let fresh = open_session(temp.path(), &registry, &sync, agent_name, "new.txt", load_surface).await;
    assert_selections(&fresh, &sync, "fixture/one", "low", Some("fixture/one")).await;
    fresh.kill_and_wait(None).await;
    assert_eq!(sync.load_session_id(USER, CONVERSATION).await.as_deref(), Some(SESSION));
    assert_trace(temp.path(), "new.txt", "session/new", &SAVED_WRITES);

    // The new peer process starts with the newer state, simulating a native edit
    // between closing and reopening the same session.
    let resumed = open_session(temp.path(), &registry, &sync, agent_name, "load.txt", load_surface).await;
    if expect_native {
        assert_trace(temp.path(), "load.txt", "session/load", &[]);
        let stored_model_option = (load_surface == "generic").then_some("fixture/two");
        assert_selections(&resumed, &sync, "fixture/two", "high", stored_model_option).await;

        if load_surface == "legacy" {
            resumed.kill_and_wait(None).await;
            assert_trace(temp.path(), "load.txt", "session/load", &[]);
            return;
        }
        for (key, value) in [("model", "fixture/one"), ("thinking_level", "low")] {
            let changed = resumed.set_config_option(key, value).await.unwrap();
            assert_eq!(changed.confirmation, ConfigOptionConfirmation::Observed);
        }
        assert_selections(&resumed, &sync, "fixture/one", "low", Some("fixture/one")).await;
    } else {
        assert_selections(&resumed, &sync, "fixture/one", "low", Some("fixture/one")).await;
    }
    resumed.kill_and_wait(None).await;
    assert_trace(temp.path(), "load.txt", "session/load", &SAVED_WRITES);
}

fn assert_trace(directory: &Path, name: &str, open_method: &str, expected_writes: &[&str]) {
    let trace = std::fs::read_to_string(directory.join(name)).unwrap();
    let mut lines = trace.lines();
    assert_eq!(lines.next(), Some("initialize"));
    assert_eq!(lines.next(), Some(open_method));
    let mut writes: Vec<_> = lines.collect();
    writes.sort_unstable();
    assert_eq!(writes, expected_writes, "{name}");
}

#[tokio::test]
async fn aelix_load_adopts_native_selections_before_a_later_explicit_change() {
    tokio::time::timeout(Duration::from_secs(30), check_load("aelix-acp", true, "generic"))
        .await
        .expect("Aelix selector flow timed out");
}

#[tokio::test]
async fn another_agent_still_reconciles_saved_selections_on_load() {
    tokio::time::timeout(Duration::from_secs(30), check_load("other-acp", false, "generic"))
        .await
        .expect("non-Aelix selector flow timed out");
}

#[tokio::test]
async fn aelix_legacy_model_load_clears_the_saved_generic_model_selection() {
    tokio::time::timeout(Duration::from_secs(30), check_load("aelix-acp", true, "legacy"))
        .await
        .expect("Aelix legacy model flow timed out");
}

async fn prompt(instance: &AgentInstance, content: &str) -> Result<(), AgentSendError> {
    instance
        .send_message(SendMessageData {
            content: content.into(),
            msg_id: content.into(),
            turn_id: None,
            hidden_input_id: None,
            files: vec![],
            attachments: Vec::new(),
            inject_skills: vec![],
        })
        .await
}

fn prompt_trace(directory: &Path, name: &str) -> Vec<String> {
    std::fs::read_to_string(directory.join(name))
        .unwrap()
        .lines()
        .filter_map(|line| line.strip_prefix("session/prompt "))
        .map(|text| serde_json::from_str(text).unwrap())
        .collect()
}

async fn prelude_pending(sync: &AcpSessionSyncService) -> bool {
    sync.repo()
        .get_for_user(USER, CONVERSATION)
        .await
        .unwrap()
        .unwrap()
        .has_pending_aelix_prelude(SESSION)
}

#[tokio::test]
async fn first_slash_commands_reach_acp_verbatim_and_defer_rules_until_ordinary_text() {
    for agent_name in ["aelix-acp", "other-acp"] {
        for command in [
            "/extension install  fixture ",
            "/extension list",
            "/extension list\nMore",
            "/compact\nWith instructions",
            "/skill:fixture",
            "/rename Example",
            "/exit",
        ] {
            let (temp, registry, sync) = setup().await;
            let agent = open_session(temp.path(), &registry, &sync, agent_name, "wire.txt", "generic").await;

            for input in [command, "/extension list", "Continue", "/compact", "Continue again"] {
                prompt(&agent, input).await.unwrap();
            }

            assert_eq!(
                prompt_trace(temp.path(), "wire.txt"),
                [
                    command,
                    "/extension list",
                    "[Assistant Rules]\nFixture conversation rules\n[/Assistant Rules]\n\nContinue",
                    "/compact",
                    "Continue again",
                ],
                "{agent_name}: {command:?}"
            );
            assert!(!prelude_pending(&sync).await);
            agent.kill_and_wait(None).await;
        }
    }
}

#[tokio::test]
async fn first_ordinary_message_receives_rules_once() {
    let (temp, registry, sync) = setup().await;
    let agent = open_session(temp.path(), &registry, &sync, "aelix-acp", "wire.txt", "generic").await;

    let first = "Example command:\n/extension list";
    for input in [first, "/extension list", "Continue"] {
        prompt(&agent, input).await.unwrap();
    }

    assert_eq!(
        prompt_trace(temp.path(), "wire.txt"),
        [
            "[Assistant Rules]\nFixture conversation rules\n[/Assistant Rules]\n\nExample command:\n/extension list",
            "/extension list",
            "Continue",
        ]
    );
    agent.kill_and_wait(None).await;
}

#[tokio::test]
async fn other_acp_peers_keep_deferred_rules_across_resume_paths() {
    for (surface, session_id) in [
        ("generic", SESSION),
        ("legacy-no-load", SESSION),
        ("meta", "replacement-session"),
    ] {
        let (temp, registry, sync) = setup().await;
        let fresh = open_session(temp.path(), &registry, &sync, "other-acp", "fresh.txt", surface).await;
        prompt(&fresh, "/example").await.unwrap();
        assert_eq!(prompt_trace(temp.path(), "fresh.txt"), ["/example"]);
        assert!(prelude_pending(&sync).await);
        fresh.kill_and_wait(None).await;

        let resumed = open_session(temp.path(), &registry, &sync, "other-acp", "resume.txt", surface).await;
        assert_eq!(
            sync.load_session_id(USER, CONVERSATION).await.as_deref(),
            Some(session_id)
        );
        prompt(&resumed, "Continue").await.unwrap();
        prompt(&resumed, "Continue again").await.unwrap();
        assert_eq!(
            prompt_trace(temp.path(), "resume.txt"),
            [
                "[Assistant Rules]\nFixture conversation rules\n[/Assistant Rules]\n\nContinue",
                "Continue again",
            ]
        );
        resumed.kill_and_wait(None).await;
    }
}

#[tokio::test]
async fn aelix_delivers_the_deferred_prelude_once_after_the_session_is_reopened() {
    let (temp, registry, sync) = setup().await;
    let fresh = open_session(temp.path(), &registry, &sync, "aelix-acp", "compact.txt", "generic").await;
    prompt(&fresh, "/compact").await.unwrap();
    assert_eq!(prompt_trace(temp.path(), "compact.txt"), ["/compact"]);
    assert_selections(&fresh, &sync, "fixture/one", "low", Some("fixture/one")).await;
    fresh.kill_and_wait(None).await;

    let resumed = open_session(temp.path(), &registry, &sync, "aelix-acp", "resume.txt", "generic").await;
    prompt(&resumed, "/compact again").await.unwrap();
    prompt(&resumed, "Continue").await.unwrap();
    let prompts = prompt_trace(temp.path(), "resume.txt");
    assert_eq!(prompts[0], "/compact again");
    assert!(prompts[1].contains("Fixture conversation rules"), "{prompts:?}");
    assert!(prompts[1].ends_with("\n[/Assistant Rules]\n\nContinue"));
    resumed.kill_and_wait(None).await;

    let reopened = open_session(temp.path(), &registry, &sync, "aelix-acp", "reopen.txt", "generic").await;
    prompt(&reopened, "Continue again").await.unwrap();
    assert_eq!(prompt_trace(temp.path(), "reopen.txt"), ["Continue again"]);
    assert_eq!(sync.load_session_id(USER, CONVERSATION).await.as_deref(), Some(SESSION));
    reopened.kill_and_wait(None).await;
}

#[tokio::test]
async fn other_acp_peer_keeps_stale_session_classification_for_vendor_error() {
    let (temp, registry, sync) = setup().await;
    let instance = open_session(
        temp.path(),
        &registry,
        &sync,
        "other-acp",
        "vendor-error.txt",
        "generic",
    )
    .await;
    let error = prompt(&instance, "Report missing session with a vendor error")
        .await
        .unwrap_err();
    instance.kill_and_wait(None).await;
    assert_eq!(
        error.code(),
        Some(AgentErrorCode::UserAgentSessionNotFound),
        "{error:?}"
    );
}

#[tokio::test]
async fn malformed_model_refusal_counts_on_stdio_keep_the_code_and_drop_data() {
    let (temp, registry, sync) = setup().await;
    let instance = open_session(temp.path(), &registry, &sync, "aelix-acp", "raw-refusal.txt", "generic").await;
    let mut payloads = Vec::new();
    for text in ["Refuse with duplicate count", "Refuse with object count"] {
        let error = prompt(&instance, text).await.unwrap_err().into_stream_error();
        assert_eq!(error.code, Some(AgentErrorCode::UserAgentOperationRefused));
        assert_eq!(error.protocol_code, Some(-32004));
        payloads.push(error.data);
    }
    instance.kill_and_wait(None).await;
    assert_eq!(payloads, [None, None]);
}

#[tokio::test]
async fn fresh_model_refusal_preserves_rules_in_the_same_process() {
    check_fresh_model_refusal_preserves_rules(false).await;
}

#[tokio::test]
async fn fresh_model_refusal_preserves_rules_after_transcript_reopen() {
    check_fresh_model_refusal_preserves_rules(true).await;
}

async fn check_fresh_model_refusal_preserves_rules(reopen: bool) {
    let (temp, registry, sync, db) = setup_with_db().await;
    let surface = if reopen { "transcript-complete" } else { "generic" };
    let mut instance = open_session(temp.path(), &registry, &sync, "aelix-acp", "fresh-refusal.txt", surface).await;
    assert!(!prelude_pending(&sync).await, "a fresh prelude starts in memory");

    let error = prompt(&instance, "Choose a model first").await.unwrap_err();
    assert_eq!(error.code(), Some(AgentErrorCode::UserAgentOperationRefused));
    assert_eq!(error.stream_error().retryable, Some(false));
    let persisted_after_refusal = prelude_pending(&sync).await;
    if reopen {
        instance.kill_and_wait(None).await;
        let (manager, domain_rx) =
            build_session(temp.path(), &registry, &sync, "aelix-acp", "fresh-refusal.txt", surface).await;
        let repo = Arc::new(aionui_db::SqliteConversationRepository::new(db.pool().clone()));
        let manager = manager.with_conversation_repository(Some(repo));
        sync.attach(USER.into(), CONVERSATION.into(), domain_rx).await;
        manager.warmup_session().await.unwrap();
        let replayed: String = sqlx::query_scalar(
            "SELECT content FROM messages WHERE conversation_id = ? AND acp_native_entry_id = 'one'",
        )
        .bind(CONVERSATION)
        .fetch_one(db.pool())
        .await
        .expect("the reopen must reconcile the native transcript");
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(&replayed).unwrap()["content"],
            "From CLI"
        );
        assert!(
            prelude_pending(&sync).await,
            "transcript reconciliation must retain the prelude"
        );
        instance = AgentInstance::Acp(Arc::new(manager));
    }
    prompt(&instance, "After selecting a model").await.unwrap();
    prompt(&instance, "Second explicit send").await.unwrap();
    instance.kill_and_wait(None).await;

    let trace = std::fs::read_to_string(temp.path().join("fresh-refusal.txt")).unwrap();
    assert_eq!(trace.lines().filter(|line| *line == "session/new").count(), 1);
    assert_eq!(
        trace.lines().filter(|line| *line == "session/load").count(),
        usize::from(reopen)
    );
    assert_eq!(
        prompt_trace(temp.path(), "fresh-refusal.txt"),
        [
            "[Assistant Rules]\nFixture conversation rules\n[/Assistant Rules]\n\nChoose a model first",
            "[Assistant Rules]\nFixture conversation rules\n[/Assistant Rules]\n\nAfter selecting a model",
            "Second explicit send",
        ]
    );
    assert!(persisted_after_refusal);
    assert!(!prelude_pending(&sync).await);
}

#[tokio::test]
async fn fresh_prelude_is_not_restored_for_other_refusals_or_after_activity() {
    for (text, code) in [
        (
            "Fail after dispatch without activity",
            AgentErrorCode::UserAgentTurnFailedAfterDispatch,
        ),
        ("Busy before work", AgentErrorCode::UserAgentBusy),
        ("Reject before work", AgentErrorCode::UserAgentInvalidParams),
        (
            "Report activity then require model",
            AgentErrorCode::UserAgentOperationRefused,
        ),
        ("Refuse with duplicate count", AgentErrorCode::UserAgentOperationRefused),
    ] {
        let (temp, registry, sync) = setup().await;
        let instance = open_session(
            temp.path(),
            &registry,
            &sync,
            "aelix-acp",
            "other-refusal.txt",
            "generic",
        )
        .await;
        let error = prompt(&instance, text).await.unwrap_err();
        assert_eq!(error.code(), Some(code), "{text}");
        assert!(!prelude_pending(&sync).await, "{text}");
        prompt(&instance, "Another explicit send").await.unwrap();
        instance.kill_and_wait(None).await;

        let sent = prompt_trace(temp.path(), "other-refusal.txt");
        assert_eq!(sent.len(), 2, "{text}");
        assert!(sent[0].starts_with("[Assistant Rules]\n"), "{text}");
        assert_eq!(sent[1], "Another explicit send", "{text}");
    }
}

#[tokio::test]
async fn model_selection_refusal_restores_the_prelude_for_the_next_explicit_send() {
    let (temp, registry, sync) = setup().await;
    let first = open_session(temp.path(), &registry, &sync, "aelix-acp", "refused.txt", "generic").await;
    prompt(&first, "/help").await.unwrap();
    assert!(prelude_pending(&sync).await);

    let error = prompt(&first, "Choose a model first").await.unwrap_err();
    assert_eq!(error.code(), Some(AgentErrorCode::UserAgentOperationRefused));
    assert_eq!(error.stream_error().retryable, Some(false));
    let sent = prompt_trace(temp.path(), "refused.txt");
    assert_eq!(sent.len(), 2);
    assert_eq!(sent[0], "/help");
    assert!(sent[1].contains("Fixture conversation rules"));
    first.kill_and_wait(None).await;

    let reopened = open_session(temp.path(), &registry, &sync, "aelix-acp", "selected.txt", "generic").await;
    prompt(&reopened, "Explicit send after reopening").await.unwrap();
    prompt(&reopened, "Second explicit send").await.unwrap();
    let sent = prompt_trace(temp.path(), "selected.txt");
    reopened.kill_and_wait(None).await;
    assert_eq!(
        sent,
        [
            "[Assistant Rules]\nFixture conversation rules\n[/Assistant Rules]\n\nExplicit send after reopening",
            "Second explicit send",
        ]
    );
    assert!(!prelude_pending(&sync).await);
}

#[tokio::test]
async fn aelix_keeps_its_deferred_prelude_after_a_confirmed_request_rejection() {
    for (text, code) in [
        ("Reject before work", AgentErrorCode::UserAgentInvalidParams),
        ("Busy before work", AgentErrorCode::UserAgentBusy),
    ] {
        let (temp, registry, sync) = setup().await;
        let first = open_session(temp.path(), &registry, &sync, "aelix-acp", "reject.txt", "generic").await;
        assert_selections(&first, &sync, "fixture/one", "low", Some("fixture/one")).await;
        prompt(&first, "/compact").await.unwrap();
        assert!(prelude_pending(&sync).await);

        let error = prompt(&first, text).await.unwrap_err();
        assert_eq!(error.code(), Some(code));
        assert_eq!(error.stream_error().retryable, Some(false));
        assert!(prelude_pending(&sync).await);
        let prompts = prompt_trace(temp.path(), "reject.txt");
        assert_eq!(prompts.len(), 2, "the rejected request must not be sent again");
        assert!(prompts[1].starts_with("[Assistant Rules]\n"));
        first.kill_and_wait(None).await;

        let reopened = open_session(temp.path(), &registry, &sync, "aelix-acp", "restored.txt", "generic").await;
        prompt(&reopened, "Accepted request").await.unwrap();
        prompt(&reopened, "Independent next request").await.unwrap();
        let prompts = prompt_trace(temp.path(), "restored.txt");
        assert!(prompts[0].starts_with("[Assistant Rules]\n"));
        assert!(prompts[0].ends_with("\n[/Assistant Rules]\n\nAccepted request"));
        assert_eq!(prompts[1], "Independent next request");
        assert!(!prelude_pending(&sync).await);
        reopened.kill_and_wait(None).await;
    }
}

#[tokio::test]
async fn aelix_does_not_restore_a_deferred_prelude_after_activity_or_transport_loss() {
    for (text, code) in [
        (
            "Fail after dispatch without activity",
            AgentErrorCode::UserAgentTurnFailedAfterDispatch,
        ),
        ("Report activity then reject", AgentErrorCode::UserAgentInvalidParams),
        ("Report activity then busy", AgentErrorCode::UserAgentBusy),
        (
            "Report activity then require model",
            AgentErrorCode::UserAgentOperationRefused,
        ),
        ("Refuse with duplicate count", AgentErrorCode::UserAgentOperationRefused),
        (
            "Close after receiving prompt",
            AgentErrorCode::UserAgentPromptOutcomeUnknown,
        ),
    ] {
        let (temp, registry, sync) = setup().await;
        let first = open_session(temp.path(), &registry, &sync, "aelix-acp", "uncertain.txt", "generic").await;
        assert_selections(&first, &sync, "fixture/one", "low", Some("fixture/one")).await;
        prompt(&first, "/compact").await.unwrap();
        assert!(prelude_pending(&sync).await);

        let error = prompt(&first, text).await.unwrap_err();
        assert_eq!(error.code(), Some(code));
        assert_eq!(error.stream_error().retryable, Some(false));
        assert!(!prelude_pending(&sync).await, "{text}");
        assert_eq!(prompt_trace(temp.path(), "uncertain.txt").len(), 2, "{text}");
        first.kill_and_wait(None).await;

        let reopened = open_session(temp.path(), &registry, &sync, "aelix-acp", "new-turn.txt", "generic").await;
        prompt(&reopened, "Independent next request").await.unwrap();
        assert_eq!(prompt_trace(temp.path(), "new-turn.txt"), ["Independent next request"]);
        reopened.kill_and_wait(None).await;
    }
}

#[tokio::test]
async fn aelix_defers_and_sends_before_assignment_event_is_consumed() {
    let (temp, registry, sync) = setup().await;
    let (manager, domain_rx) =
        build_session(temp.path(), &registry, &sync, "aelix-acp", "delayed.txt", "generic").await;
    manager.warmup_session().await.unwrap();
    let instance = AgentInstance::Acp(Arc::new(manager));

    // Hold SessionAssigned in the receiver until both turns have finished.
    assert_eq!(sync.load_session_id(USER, CONVERSATION).await.as_deref(), Some(SESSION));
    prompt(&instance, "/compact").await.unwrap();
    assert_eq!(sync.load_session_id(USER, CONVERSATION).await.as_deref(), Some(SESSION));
    assert!(prelude_pending(&sync).await);
    prompt(&instance, "First ordinary input").await.unwrap();
    let prompts = prompt_trace(temp.path(), "delayed.txt");
    assert_eq!(prompts.len(), 2);
    assert_eq!(prompts[0], "/compact");
    assert!(prompts[1].ends_with("\n[/Assistant Rules]\n\nFirst ordinary input"));
    assert!(!prelude_pending(&sync).await);

    sync.attach(USER.into(), CONVERSATION.into(), domain_rx).await;
    assert_selections(&instance, &sync, "fixture/one", "low", Some("fixture/one")).await;
    assert_eq!(sync.load_session_id(USER, CONVERSATION).await.as_deref(), Some(SESSION));
    assert!(!prelude_pending(&sync).await);
    instance.kill_and_wait(None).await;
}

#[tokio::test]
async fn first_command_after_a_stale_session_defers_rules_before_assignment_event_is_consumed() {
    for clear_binding in [false, true] {
        let (temp, registry, sync) = setup().await;
        let repo = sync.repo();
        assert!(
            repo.update_session_id_for_user(USER, CONVERSATION, "stale-session")
                .await
                .unwrap()
        );
        assert!(
            repo.update_aelix_prelude_for_user(
                USER,
                CONVERSATION,
                "stale-session",
                aionui_db::AelixPreludeChange::Defer,
            )
            .await
            .unwrap()
        );
        if clear_binding {
            assert!(repo.clear_session_id_for_user(USER, CONVERSATION).await.unwrap());
        }

        let (manager, _domain_rx) =
            build_session(temp.path(), &registry, &sync, "aelix-acp", "stale.txt", "generic").await;
        manager.warmup_session().await.unwrap();
        let agent = AgentInstance::Acp(Arc::new(manager));

        assert_eq!(sync.load_session_id(USER, CONVERSATION).await.as_deref(), Some(SESSION));
        prompt(&agent, "/extension list").await.unwrap();
        assert!(prelude_pending(&sync).await);
        prompt(&agent, "Continue").await.unwrap();
        prompt(&agent, "Continue again").await.unwrap();
        assert_eq!(
            prompt_trace(temp.path(), "stale.txt"),
            [
                "/extension list",
                "[Assistant Rules]\nFixture conversation rules\n[/Assistant Rules]\n\nContinue",
                "Continue again",
            ]
        );
        assert!(!prelude_pending(&sync).await);
        agent.kill_and_wait(None).await;
    }
}

#[tokio::test]
async fn aelix_does_not_dispatch_or_auto_replay_when_the_prelude_binding_really_changes() {
    let (temp, registry, sync) = setup().await;
    let instance = open_session(temp.path(), &registry, &sync, "aelix-acp", "rebound.txt", "generic").await;
    assert_selections(&instance, &sync, "fixture/one", "low", Some("fixture/one")).await;
    prompt(&instance, "/compact").await.unwrap();
    assert!(prelude_pending(&sync).await);
    assert!(
        sync.repo()
            .update_session_id_for_user(USER, CONVERSATION, "replacement")
            .await
            .unwrap()
    );

    let error = prompt(&instance, "Must stay in the original session")
        .await
        .unwrap_err();
    assert_eq!(error.stream_error().retryable, Some(false));
    assert_eq!(
        error.stream_error().detail.as_deref(),
        Some("The ACP session binding changed")
    );
    assert_eq!(prompt_trace(temp.path(), "rebound.txt"), ["/compact"]);
    assert_eq!(
        sync.load_session_id(USER, CONVERSATION).await.as_deref(),
        Some("replacement")
    );
    assert!(!prelude_pending(&sync).await);
    instance.kill_and_wait(None).await;
}

async fn setup_with_cleared_binding() -> (tempfile::TempDir, Arc<AgentRegistry>, Arc<AcpSessionSyncService>) {
    let (temp, registry, sync) = setup().await;
    let repo = sync.repo();
    assert!(
        repo.update_session_id_for_user(USER, CONVERSATION, SESSION)
            .await
            .unwrap()
    );
    assert!(
        repo.update_aelix_prelude_for_user(USER, CONVERSATION, SESSION, AelixPreludeChange::Defer)
            .await
            .unwrap()
    );
    assert!(repo.clear_session_id_for_user(USER, CONVERSATION).await.unwrap());
    (temp, registry, sync)
}

#[tokio::test]
async fn reused_id_after_clear_accepts_first_command_before_event_consumer_attaches() {
    let (temp, registry, sync) = setup_with_cleared_binding().await;
    let (manager, _domain_rx) = build_session(temp.path(), &registry, &sync, "aelix-acp", "reuse.txt", "generic").await;
    manager.warmup_session().await.unwrap();
    let agent = AgentInstance::Acp(Arc::new(manager));

    // The event stays queued, matching production warmup before attach.
    prompt(&agent, "/extension list").await.unwrap();
    assert_eq!(prompt_trace(temp.path(), "reuse.txt"), ["/extension list"]);
    assert!(prelude_pending(&sync).await);
    prompt(&agent, "Continue").await.unwrap();
    assert_eq!(
        prompt_trace(temp.path(), "reuse.txt")[1],
        "[Assistant Rules]\nFixture conversation rules\n[/Assistant Rules]\n\nContinue"
    );
    assert!(!prelude_pending(&sync).await);
    agent.kill_and_wait(None).await;
}

#[tokio::test]
async fn reused_id_after_clear_does_not_restore_old_rules_after_first_plain_prompt() {
    let (temp, registry, sync) = setup_with_cleared_binding().await;
    let fresh = open_session(temp.path(), &registry, &sync, "aelix-acp", "fresh.txt", "generic").await;
    assert_selections(&fresh, &sync, "fixture/one", "low", Some("fixture/one")).await;
    assert_eq!(sync.load_session_id(USER, CONVERSATION).await.as_deref(), Some(SESSION));
    prompt(&fresh, "First").await.unwrap();
    assert_eq!(
        prompt_trace(temp.path(), "fresh.txt"),
        ["[Assistant Rules]\nFixture conversation rules\n[/Assistant Rules]\n\nFirst"]
    );
    fresh.kill_and_wait(None).await;

    let resumed = open_session(temp.path(), &registry, &sync, "aelix-acp", "resumed.txt", "generic").await;
    prompt(&resumed, "Second").await.unwrap();
    assert_eq!(prompt_trace(temp.path(), "resumed.txt"), ["Second"]);
    resumed.kill_and_wait(None).await;
}

#[tokio::test]
async fn fork_point_reaches_the_agent_and_a_refusal_keeps_its_reason() {
    for (surface, refusal) in [
        ("fork-point", None),
        ("fork-point-refused", Some("FORK_POINT_UNAVAILABLE")),
        ("fork-point-unsupported", Some("FORK_POINT_UNSUPPORTED")),
    ] {
        let (temp, registry, sync) = setup().await;
        let (manager, _domain_rx) =
            build_session(temp.path(), &registry, &sync, "aelix-acp", "fork.txt", surface).await;
        let result = manager.warmup_session().await;
        let trace = std::fs::read_to_string(temp.path().join("fork.txt")).unwrap();
        let sent = trace.lines().find(|line| line.starts_with("session/fork"));
        assert!(!trace.contains("session/new"), "{surface}: {trace}");
        match refusal {
            None => {
                result.unwrap();
                assert_eq!(manager.session_id().await.as_deref(), Some("forked-session"));
            }
            Some(reason) => {
                let error = result.unwrap_err();
                assert!(
                    matches!(&error, aionui_ai_agent::AgentError::Conflict(message) if message.starts_with(reason)),
                    "{surface}: {error:?}"
                );
            }
        }
        // Nothing is sent to an agent that cannot cut there. The child is
        // published by the caller, so no path binds it here.
        let expected = r#"session/fork {"aelix/forkPoint": {"entryId": "entry", "nativeSessionId": "native"}}"#;
        assert_eq!(sent, (surface != "fork-point-unsupported").then_some(expected));
        assert_eq!(sync.load_session_id(USER, CONVERSATION).await, None);
        AgentInstance::Acp(Arc::new(manager)).kill_and_wait(None).await;
    }
}

#[tokio::test]
async fn unbound_generic_fork_recovers_before_event_consumer_attaches() {
    let (temp, registry, sync) = setup().await;
    let (manager, _domain_rx) =
        build_session(temp.path(), &registry, &sync, "other-acp", "fork.txt", "fork-recovery").await;
    let result = manager.warmup_session().await;
    let trace = std::fs::read_to_string(temp.path().join("fork.txt")).unwrap();
    assert!(
        trace.contains("session/fork\nsession/set_config_option forked-session\nsession/new\n"),
        "{trace}"
    );
    assert!(result.is_ok(), "{result:?}; {trace}");
    assert_eq!(sync.load_session_id(USER, CONVERSATION).await.as_deref(), Some(SESSION));

    let agent = AgentInstance::Acp(Arc::new(manager));
    prompt(&agent, "/example").await.unwrap();
    assert!(prelude_pending(&sync).await);
    prompt(&agent, "Continue").await.unwrap();
    prompt(&agent, "Continue again").await.unwrap();
    assert_eq!(
        prompt_trace(temp.path(), "fork.txt"),
        [
            "/example",
            "[Assistant Rules]\nFixture conversation rules\n[/Assistant Rules]\n\nContinue",
            "Continue again",
        ]
    );
    assert!(!prelude_pending(&sync).await);
    agent.kill_and_wait(None).await;
}

#[tokio::test]
async fn non_commands_receive_the_first_prompt_rules() {
    for agent_name in ["aelix-acp", "other-acp"] {
        for text in [
            "/Users/fixture/Documents",
            "/compact/archive",
            "//host/Documents",
            "/extension\nlist",
            "/extension\tlist",
            " /extension list",
            "\n/extension list",
            "https://example.test",
            "/",
        ] {
            let (temp, registry, sync) = setup().await;
            let agent = open_session(temp.path(), &registry, &sync, agent_name, "plain.txt", "generic").await;
            prompt(&agent, text).await.unwrap();
            assert_eq!(
                prompt_trace(temp.path(), "plain.txt"),
                [format!(
                    "[Assistant Rules]\nFixture conversation rules\n[/Assistant Rules]\n\n{text}"
                )],
                "{agent_name}: {text:?}"
            );
            assert!(!prelude_pending(&sync).await);
            agent.kill_and_wait(None).await;
        }
    }
}

#[tokio::test]
async fn first_absolute_path_is_ordinary_text_without_a_configured_prelude() {
    let (temp, registry, sync) = setup().await;
    let agent = open_session(temp.path(), &registry, &sync, "aelix-acp", "no-rules.txt", "no-rules").await;

    prompt(&agent, "/Users/fixture/Documents").await.unwrap();

    assert_eq!(
        prompt_trace(temp.path(), "no-rules.txt"),
        ["\n/Users/fixture/Documents"]
    );
    assert!(!prelude_pending(&sync).await);
    agent.kill_and_wait(None).await;
}

const RULES: &str = "[Assistant Rules]\nFixture conversation rules\n[/Assistant Rules]";

/// With the markers around them, longer than the 1 MiB that the agent takes with
/// the request that opens a session.
fn oversized_rules() -> String {
    "x".repeat(1024 * 1024)
}

/// The requests that opened a session, with their metadata.
fn opens(directory: &Path, name: &str) -> Vec<serde_json::Value> {
    std::fs::read_to_string(directory.join(format!("{name}.opens")))
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect()
}

#[tokio::test]
async fn rules_travel_with_every_open_and_prompts_stay_verbatim_when_the_agent_takes_them_there() {
    let instructions = serde_json::json!({ "aelix/sessionInstructions": { "version": 1, "text": RULES } });
    let (temp, registry, sync) = setup().await;
    let fresh = open_session(temp.path(), &registry, &sync, "aelix-acp", "new.txt", "instructions").await;
    for input in ["Compare the two reports", "/compact", "Continue"] {
        prompt(&fresh, input).await.unwrap();
    }
    fresh.kill_and_wait(None).await;
    assert_eq!(
        opens(temp.path(), "new.txt"),
        [serde_json::json!(["session/new", instructions])]
    );
    assert_eq!(
        prompt_trace(temp.path(), "new.txt"),
        ["Compare the two reports", "/compact", "Continue"]
    );

    let resumed = open_session(temp.path(), &registry, &sync, "aelix-acp", "load.txt", "instructions").await;
    prompt(&resumed, "After reopening").await.unwrap();
    resumed.kill_and_wait(None).await;
    assert_eq!(
        opens(temp.path(), "load.txt"),
        [serde_json::json!(["session/load", instructions])]
    );
    assert_eq!(prompt_trace(temp.path(), "load.txt"), ["After reopening"]);
    assert!(!prelude_pending(&sync).await);
}

#[tokio::test]
async fn a_guarded_fork_carries_the_rules_beside_its_native_reference() {
    let point = serde_json::json!({ "nativeSessionId": "native", "entryId": "entry" });
    for (surface, key, reference) in [
        ("fork-instructions", "aelix/expectedHead", "parent-turn".into()),
        ("fork-point-instructions", "aelix/forkPoint", point),
    ] {
        let (temp, registry, sync) = setup().await;
        let fork = open_session(temp.path(), &registry, &sync, "aelix-acp", "fork.txt", surface).await;
        prompt(&fork, "In the fork").await.unwrap();
        fork.kill_and_wait(None).await;
        assert_eq!(
            opens(temp.path(), "fork.txt"),
            [serde_json::json!(["session/fork", {
                "aelix/sessionInstructions": { "version": 1, "text": RULES },
                key: reference,
            }])]
        );
        assert_eq!(prompt_trace(temp.path(), "fork.txt"), ["In the fork"]);
    }
}

fn quiet_profile() -> AelixProfileRef {
    AelixProfileRef {
        name: "quiet".into(),
        scope: "user".into(),
        revision: format!("sha256:{}", "1d".repeat(32)),
    }
}

fn under_quiet_profile() -> serde_json::Value {
    serde_json::json!({ "aelix/sessionProfile": { "version": 1, "profile": quiet_profile() } })
}

/// The session that an earlier run left with the conversation.
async fn bind_session(sync: &AcpSessionSyncService, session_id: &str) {
    let repo = sync.repo();
    assert!(
        repo.update_session_id_for_user(USER, CONVERSATION, session_id)
            .await
            .unwrap()
    );
}

#[tokio::test]
async fn every_new_session_names_the_aelix_profile_and_a_load_leaves_it_to_the_agent() {
    let (temp, registry, sync) = setup().await;
    let fresh = open_session(temp.path(), &registry, &sync, "aelix-acp", "new.txt", "profile").await;
    fresh.kill_and_wait(None).await;
    let opened_new = serde_json::json!(["session/new", under_quiet_profile()]);
    let opened_load = serde_json::json!(["session/load", null]);
    assert_eq!(opens(temp.path(), "new.txt"), [opened_new.clone()]);

    let resumed = open_session(temp.path(), &registry, &sync, "aelix-acp", "load.txt", "profile").await;
    resumed.kill_and_wait(None).await;
    assert_eq!(opens(temp.path(), "load.txt"), [opened_load.clone()]);

    // The agent lost the session, so a new one replaces it.
    bind_session(&sync, "lost-session").await;
    let replaced = open_session(temp.path(), &registry, &sync, "aelix-acp", "lost.txt", "profile").await;
    replaced.kill_and_wait(None).await;
    assert_eq!(opens(temp.path(), "lost.txt"), [opened_load, opened_new]);
    assert_eq!(sync.load_session_id(USER, CONVERSATION).await.as_deref(), Some(SESSION));
}

#[tokio::test]
async fn a_resume_through_a_new_session_names_the_aelix_profile_beside_its_own_metadata() {
    let (temp, registry, sync) = setup().await;
    bind_session(&sync, SESSION).await;
    let resumed = open_session(temp.path(), &registry, &sync, "other-acp", "meta.txt", "profile-meta").await;
    resumed.kill_and_wait(None).await;
    let mut meta = under_quiet_profile();
    meta["claudeCode"] = serde_json::json!({ "options": { "resume": SESSION } });
    assert_eq!(
        opens(temp.path(), "meta.txt"),
        [serde_json::json!(["session/new", meta])]
    );
}

#[tokio::test]
async fn a_session_that_cannot_get_its_aelix_profile_is_not_opened() {
    for (surface, stored, requests) in [
        ("no-profile", None, vec!["initialize"]),
        ("no-profile", Some("lost-session"), vec!["initialize", "session/load"]),
        // Nothing would tell this agent which profile the stored session has.
        ("profile-no-load", Some(SESSION), vec!["initialize"]),
    ] {
        let (temp, registry, sync) = setup().await;
        if let Some(stored) = stored {
            bind_session(&sync, stored).await;
        }
        let (manager, _domain_rx) =
            build_session(temp.path(), &registry, &sync, "aelix-acp", "refused.txt", surface).await;
        for _ in 0..2 {
            let refused = manager.warmup_session().await.unwrap_err();
            assert!(
                matches!(
                    &refused,
                    AgentError::Acp(AcpError::ApplicationError { code: -32004, data: Some(data), .. })
                        if *data == serde_json::json!({
                            "kind": "restrictions_unenforceable", "methods": ["agents/use"]
                        })
                ),
                "{surface}: {refused:?}"
            );
        }
        let agent = AgentInstance::Acp(Arc::new(manager));
        let refused = prompt(&agent, "Hello").await.unwrap_err();
        assert_eq!(refused.code(), Some(AgentErrorCode::UserAgentOperationRefused));
        agent.kill_and_wait(None).await;
        let trace = std::fs::read_to_string(temp.path().join("refused.txt")).unwrap();
        assert_eq!(trace.lines().collect::<Vec<_>>(), requests, "{surface}");
    }
}

#[tokio::test]
async fn the_first_prompt_carries_the_rules_that_the_open_request_does_not() {
    let oversized = RULES.replace("Fixture conversation rules", &oversized_rules());
    for (surface, first_prompt) in [
        ("generic", format!("{RULES}\n\nHello")),
        ("oversized-instructions", format!("{oversized}\n\nHello")),
        ("no-rules", "Hello".to_owned()),
    ] {
        let (temp, registry, sync) = setup().await;
        let agent = open_session(temp.path(), &registry, &sync, "aelix-acp", "plain.txt", surface).await;
        prompt(&agent, "Hello").await.unwrap();
        agent.kill_and_wait(None).await;
        assert_eq!(
            opens(temp.path(), "plain.txt"),
            [serde_json::json!(["session/new", null])],
            "{surface}"
        );
        assert!(prompt_trace(temp.path(), "plain.txt") == [first_prompt], "{surface}");
    }
}

#[tokio::test]
async fn rules_an_earlier_release_deferred_reach_the_session_only_once() {
    let (temp, registry, sync) = setup().await;
    let earlier = open_session(temp.path(), &registry, &sync, "aelix-acp", "earlier.txt", "generic").await;
    prompt(&earlier, "/compact").await.unwrap();
    earlier.kill_and_wait(None).await;
    assert!(prelude_pending(&sync).await);

    let updated = open_session(
        temp.path(),
        &registry,
        &sync,
        "aelix-acp",
        "updated.txt",
        "instructions",
    )
    .await;
    prompt(&updated, "/Users/fixture/Documents").await.unwrap();
    prompt(&updated, "Continue").await.unwrap();
    updated.kill_and_wait(None).await;
    // The first ordinary input is still kept from looking like a command.
    assert_eq!(
        prompt_trace(temp.path(), "updated.txt"),
        ["\n/Users/fixture/Documents", "Continue"]
    );
    assert!(!prelude_pending(&sync).await);
}

#[tokio::test]
async fn explicit_slash_input_defers_rules_without_any_advertisement() {
    for (agent_name, load_surface) in [("aelix-acp", "generic"), ("other-acp", "no-catalog")] {
        let (temp, registry, sync) = setup().await;
        let agent = open_session(
            temp.path(),
            &registry,
            &sync,
            agent_name,
            "shape-only.txt",
            load_surface,
        )
        .await;
        prompt(&agent, "/custom:fixture").await.unwrap();

        assert_eq!(
            prompt_trace(temp.path(), "shape-only.txt"),
            ["/custom:fixture"],
            "{agent_name}"
        );
        assert!(prelude_pending(&sync).await);
        prompt(&agent, "Continue").await.unwrap();
        assert_eq!(
            prompt_trace(temp.path(), "shape-only.txt")[1],
            "[Assistant Rules]\nFixture conversation rules\n[/Assistant Rules]\n\nContinue"
        );
        assert!(!prelude_pending(&sync).await);
        agent.kill_and_wait(None).await;
    }
}

#[tokio::test]
async fn legacy_conversation_without_session_row_binds_before_its_first_command() {
    let (temp, registry, sync) = setup().await;
    let repo = sync.repo();
    assert!(repo.delete_for_user(USER, CONVERSATION).await.unwrap());
    let (manager, _domain_rx) =
        build_session(temp.path(), &registry, &sync, "aelix-acp", "legacy-row.txt", "generic").await;
    manager.warmup_session().await.unwrap();
    let agent = AgentInstance::Acp(Arc::new(manager));

    let row = repo.get_for_user(USER, CONVERSATION).await.unwrap().unwrap();
    assert_eq!(row.session_id.as_deref(), Some(SESSION));
    assert_eq!(row.agent_source, "builtin");
    assert_eq!(
        row.agent_id,
        registry.find_builtin_by_backend("gemini").await.unwrap().id
    );

    prompt(&agent, "/extension list").await.unwrap();
    assert!(prelude_pending(&sync).await);
    assert_eq!(prompt_trace(temp.path(), "legacy-row.txt"), ["/extension list"]);
    agent.kill_and_wait(None).await;
}

#[tokio::test]
async fn first_slash_prompt_with_attachments_consumes_the_prelude_as_ordinary_input() {
    for (attachment, wire_types) in [("fixture.png", vec!["text", "image"]), ("fixture.txt", vec!["text"])] {
        let (temp, registry, sync) = setup().await;
        let agent = open_session(
            temp.path(),
            &registry,
            &sync,
            "aelix-acp",
            "attachments.txt",
            "media-wire",
        )
        .await;
        let file = temp.path().join(attachment);
        std::fs::write(&file, b"wire fixture bytes").unwrap();
        let path = file.to_string_lossy().into_owned();

        agent
            .send_message(SendMessageData {
                content: format!("/extension list\n\n[[AION_FILES]]\n{path}"),
                msg_id: "attachment".into(),
                turn_id: None,
                hidden_input_id: None,
                files: vec![path.clone()],
                attachments: Vec::new(),
                inject_skills: vec![],
            })
            .await
            .unwrap();

        let captured = std::fs::read_to_string(temp.path().join("attachments.txt.blocks")).unwrap();
        let first: Vec<serde_json::Value> = serde_json::from_str(captured.lines().next().unwrap()).unwrap();
        assert_eq!(
            first
                .iter()
                .map(|block| block["type"].as_str().unwrap())
                .collect::<Vec<_>>(),
            wire_types,
            "{attachment}",
        );
        assert_eq!(
            first[0]["text"].as_str().unwrap(),
            format!(
                "[Assistant Rules]\nFixture conversation rules\n[/Assistant Rules]\n\n/extension list\n\n[[AION_FILES]]\n{path}"
            ),
            "{attachment}",
        );
        assert!(!prelude_pending(&sync).await, "{attachment}");
        prompt(&agent, "Continue").await.unwrap();
        assert_eq!(
            prompt_trace(temp.path(), "attachments.txt")[1],
            "Continue",
            "{attachment}"
        );
        agent.kill_and_wait(None).await;
    }
}

#[tokio::test]
async fn transcript_load_applies_only_complete_success_for_a_capable_session() {
    use aionui_db::{IConversationRepository, SqliteConversationRepository, models::MessageRow};

    for surface in [
        "transcript-complete",
        "transcript-no-session-capability",
        "transcript-no-marker",
        "transcript-unavailable",
        "transcript-partial",
        "transcript-untagged-display",
        "transcript-missing-final-part",
        "transcript-count-extra",
        "transcript-count-ok",
    ] {
        let (temp, registry, sync, db) = setup_with_db().await;
        sync.repo()
            .update_session_id_for_user(USER, CONVERSATION, SESSION)
            .await
            .unwrap();
        let repo = Arc::new(SqliteConversationRepository::new(db.pool().clone()));
        let legacy = MessageRow {
            id: "existing-host-history".into(),
            conversation_id: CONVERSATION.into(),
            msg_id: None,
            r#type: "text".into(),
            content: r#"{"content":"Only in Host DB"}"#.into(),
            position: Some("left".into()),
            status: Some("finish".into()),
            hidden: false,
            created_at: 20,
            backend_turn_id: None,
        };
        repo.insert_message(USER, &legacy).await.unwrap();
        let (manager, domain_rx) = build_session(temp.path(), &registry, &sync, "aelix-acp", "load.txt", surface).await;
        let manager = manager.with_conversation_repository(Some(repo.clone()));
        sync.attach(USER.into(), CONVERSATION.into(), domain_rx).await;
        let result = manager.warmup_session().await;
        if surface == "transcript-unavailable" {
            assert!(
                result
                    .unwrap_err()
                    .to_string()
                    .contains("Native session history is unavailable")
            );
        } else {
            result.unwrap();
        }
        let applied = matches!(surface, "transcript-complete" | "transcript-count-ok");
        if applied {
            assert!(
                repo.get_message(USER, CONVERSATION, &legacy.id)
                    .await
                    .unwrap()
                    .is_none()
            );
            let content: String = sqlx::query_scalar("SELECT content FROM messages WHERE acp_native_entry_id = 'one'")
                .fetch_one(db.pool())
                .await
                .unwrap();
            assert_eq!(
                serde_json::from_str::<serde_json::Value>(&content).unwrap()["content"],
                if surface == "transcript-count-ok" {
                    "From CLI tail"
                } else {
                    "From CLI"
                }
            );
        } else {
            assert_eq!(
                repo.get_message(USER, CONVERSATION, &legacy.id).await.unwrap(),
                Some(legacy)
            );
        }
        let (count,): (i64,) = sqlx::query_as("SELECT count(*) FROM acp_transcript_display_archive")
            .fetch_one(db.pool())
            .await
            .unwrap();
        assert_eq!(count, i64::from(applied), "{surface}");
        AgentInstance::Acp(Arc::new(manager)).kill_and_wait(None).await;
    }
}

#[tokio::test]
async fn a_long_session_is_loaded_from_its_newest_part_to_its_front() {
    use aionui_db::{IConversationRepository, SqliteConversationRepository, models::MessageRow};

    let (temp, registry, sync, db) = setup_with_db().await;
    let sessions = sync.repo();
    sessions
        .update_session_id_for_user(USER, CONVERSATION, SESSION)
        .await
        .unwrap();
    let repo = Arc::new(SqliteConversationRepository::new(db.pool().clone()));
    // What the user typed is the evidence that the rules are the Host's.
    let typed = MessageRow {
        id: "typed".into(),
        conversation_id: CONVERSATION.into(),
        msg_id: Some("typed".into()),
        r#type: "text".into(),
        content: serde_json::json!({ "content": "First" }).to_string(),
        position: Some("right".into()),
        status: Some("finish".into()),
        hidden: false,
        created_at: 1,
        backend_turn_id: None,
    };
    repo.insert_message(USER, &typed).await.unwrap();
    let surface = "transcript-pages";
    let (manager, domain_rx) = build_session(temp.path(), &registry, &sync, "aelix-acp", "pages.txt", surface).await;
    let manager = manager.with_conversation_repository(Some(repo.clone()));
    sync.attach(USER.into(), CONVERSATION.into(), domain_rx).await;
    manager.warmup_session().await.unwrap();
    let shown = async || -> Vec<String> {
        sqlx::query_scalar(
            "SELECT COALESCE(json_extract(content, '$.content'), json_extract(content, '$.update.tool_call_id'))
             FROM messages ORDER BY created_at, id",
        )
        .fetch_all(db.pool())
        .await
        .unwrap()
    };
    let older = async || repo.older_acp_history(USER, CONVERSATION).await.unwrap();
    assert_eq!(
        (shown().await, older().await.as_deref()),
        (vec!["Newest".into()], Some("five"))
    );

    // A page with a missing message, one that starts where it should end, an
    // unknown update and an unknown entry change nothing.
    for entry in ["gap", "endless", "untyped", "unknown"] {
        manager.load_older_history(entry).await.unwrap_err();
    }
    assert_eq!(
        (shown().await, older().await.as_deref()),
        (vec!["Newest".into()], Some("five"))
    );

    // The page brings the card of a child that its worker lost. The calls of
    // the child itself are not messages of the chat.
    assert!(manager.load_older_history("five").await.unwrap());
    assert_eq!(shown().await, ["Third", "Fourth", "call", "Newest"]);
    let child: (String, String) = sqlx::query_as(
        "SELECT json_extract(content, '$._meta.\"aelix/subagents\".children[0].state'),
                json_extract(content, '$._meta.\"aelix/child\".closedBy') FROM messages WHERE type = 'acp_tool_call'",
    )
    .fetch_one(db.pool())
    .await
    .unwrap();
    assert_eq!(child, ("stopped".into(), "adapter".into()));
    assert_eq!(older().await.as_deref(), Some("three"));
    // A second request for the same page came too late.
    assert!(!manager.load_older_history("five").await.unwrap());
    assert!(manager.load_older_history("three").await.unwrap());
    assert_eq!(shown().await, ["First", "Second", "Third", "Fourth", "call", "Newest"]);
    assert_eq!(older().await, None);
    AgentInstance::Acp(Arc::new(manager)).kill_and_wait(None).await;
}

/// The agent of a Team member has the instructions that the Team wraps around
/// each message. Only the Host has what the user wrote, so no replay and no
/// older page changes it, whatever the agent offers.
#[tokio::test]
async fn a_team_member_keeps_the_messages_of_the_host() {
    use aionui_db::{IConversationRepository, SqliteConversationRepository, models::MessageRow};

    let (temp, registry, sync, db) = setup_with_db().await;
    sync.repo()
        .update_session_id_for_user(USER, CONVERSATION, SESSION)
        .await
        .unwrap();
    let repo = Arc::new(SqliteConversationRepository::new(db.pool().clone()));
    let written = MessageRow {
        id: "written".into(),
        conversation_id: CONVERSATION.into(),
        msg_id: None,
        r#type: "text".into(),
        content: r#"{"content":"What the user wrote"}"#.into(),
        position: Some("right".into()),
        status: Some("finish".into()),
        hidden: false,
        created_at: 20,
        backend_turn_id: None,
    };
    repo.insert_message(USER, &written).await.unwrap();
    let open = async |team: Option<&'static str>, surface: &str| {
        let peer = (temp.path(), &registry, &sync, "aelix-acp", "team.txt");
        let (manager, domain_rx) = build_session_of(team, peer.0, peer.1, peer.2, peer.3, peer.4, surface).await;
        sync.attach(USER.into(), CONVERSATION.into(), domain_rx).await;
        let manager = manager.with_conversation_repository(Some(repo.clone()));
        manager.warmup_session().await.unwrap();
        manager
    };
    let rows = async || -> Vec<String> {
        sqlx::query_scalar("SELECT id FROM messages ORDER BY created_at, id")
            .fetch_all(db.pool())
            .await
            .unwrap()
    };

    for surface in ["transcript-complete", "transcript-pages"] {
        let manager = open(Some("default"), surface).await;
        assert_eq!(rows().await, ["written"], "{surface}");
        assert_eq!(repo.older_acp_history(USER, CONVERSATION).await.unwrap(), None);
        AgentInstance::Acp(Arc::new(manager)).kill_and_wait(None).await;
    }

    // An earlier release has replayed the newest part of this chat.
    let manager = open(None, "transcript-pages").await;
    AgentInstance::Acp(Arc::new(manager)).kill_and_wait(None).await;
    let replayed = rows().await;
    let older = repo.older_acp_history(USER, CONVERSATION).await.unwrap();
    assert_eq!(older.as_deref(), Some("five"));
    let manager = open(Some("default"), "transcript-pages").await;
    assert!(manager.load_older_history("five").await.unwrap());
    assert_eq!(rows().await, replayed);
    assert_eq!(repo.older_acp_history(USER, CONVERSATION).await.unwrap(), None);
    AgentInstance::Acp(Arc::new(manager)).kill_and_wait(None).await;
}

/// A terminal session with a damaged line has no earlier view to protect.
#[tokio::test]
async fn a_replay_of_a_damaged_session_fills_only_an_empty_conversation() {
    use aionui_db::{IConversationRepository, SqliteConversationRepository, models::MessageRow};

    for has_history in [false, true] {
        let (temp, registry, sync, db) = setup_with_db().await;
        sync.repo()
            .update_session_id_for_user(USER, CONVERSATION, SESSION)
            .await
            .unwrap();
        let repo = Arc::new(SqliteConversationRepository::new(db.pool().clone()));
        if has_history {
            let earlier = MessageRow {
                id: "earlier".into(),
                conversation_id: CONVERSATION.into(),
                msg_id: None,
                r#type: "text".into(),
                content: r#"{"content":"Earlier view"}"#.into(),
                position: Some("left".into()),
                status: Some("finish".into()),
                hidden: false,
                created_at: 20,
                backend_turn_id: None,
            };
            repo.insert_message(USER, &earlier).await.unwrap();
        }
        let surface = "transcript-recovered";
        let (manager, domain_rx) = build_session(temp.path(), &registry, &sync, "aelix-acp", "load.txt", surface).await;
        let manager = manager.with_conversation_repository(Some(repo.clone()));
        sync.attach(USER.into(), CONVERSATION.into(), domain_rx).await;
        manager.warmup_session().await.unwrap();
        let shown: Vec<String> = sqlx::query_scalar("SELECT json_extract(content, '$.content') FROM messages")
            .fetch_all(db.pool())
            .await
            .unwrap();
        assert_eq!(shown, [if has_history { "Earlier view" } else { "From CLI" }]);
        AgentInstance::Acp(Arc::new(manager)).kill_and_wait(None).await;
    }
}

#[tokio::test]
async fn failed_hidden_prompt_keeps_its_native_key_and_syncs_cli_history() {
    verify_hidden_outcome("transcript-hidden-failed").await;
}

#[tokio::test]
async fn cancelled_hidden_prompt_keeps_its_native_key_and_syncs_cli_history() {
    verify_hidden_outcome("transcript-hidden-cancelled").await;
}

async fn verify_hidden_outcome(surface: &str) {
    use aionui_db::{IConversationRepository, SqliteConversationRepository, models::MessageRow};

    let (temp, registry, sync, db) = setup_with_db().await;
    let repo = Arc::new(SqliteConversationRepository::new(db.pool().clone()));
    let (manager, domain_rx) = build_session(temp.path(), &registry, &sync, "aelix-acp", "hidden.txt", surface).await;
    let manager = manager.with_conversation_repository(Some(repo.clone()));
    sync.attach(USER.into(), CONVERSATION.into(), domain_rx).await;
    manager.warmup_session().await.unwrap();
    let agent = AgentInstance::Acp(Arc::new(manager));
    let hidden = MessageRow {
        id: "hidden-echo".into(),
        conversation_id: CONVERSATION.into(),
        msg_id: Some("hidden-echo".into()),
        r#type: "text".into(),
        content: r#"{"content":"Hidden input"}"#.into(),
        position: Some("right".into()),
        status: Some("finish".into()),
        hidden: true,
        created_at: 20,
        backend_turn_id: None,
    };
    repo.insert_message(USER, &hidden).await.unwrap();

    let result = agent
        .send_message(SendMessageData {
            content: "Hidden input".into(),
            msg_id: "turn-output".into(),
            turn_id: None,
            hidden_input_id: Some(hidden.id.clone()),
            files: Vec::new(),
            attachments: Vec::new(),
            inject_skills: Vec::new(),
        })
        .await;
    if surface == "transcript-hidden-failed" {
        assert_eq!(result.unwrap_err().stream_error().protocol_code, Some(-33002));
    } else {
        result.unwrap();
    }
    let native: (String, String) =
        sqlx::query_as("SELECT acp_native_session_id, acp_native_entry_id FROM messages WHERE id = 'hidden-echo'")
            .fetch_one(db.pool())
            .await
            .unwrap();
    assert_eq!(native, ("native".into(), "hidden-live".into()));
    agent.kill_and_wait(None).await;

    for _ in 0..2 {
        let (manager, domain_rx) = build_session(
            temp.path(),
            &registry,
            &sync,
            "aelix-acp",
            "loaded.txt",
            "transcript-after-hidden",
        )
        .await;
        let manager = manager.with_conversation_repository(Some(repo.clone()));
        sync.attach(USER.into(), CONVERSATION.into(), domain_rx).await;
        manager.warmup_session().await.unwrap();
        let rows: Vec<(String, bool)> =
            sqlx::query_as("SELECT acp_native_entry_id, hidden FROM messages ORDER BY created_at, id")
                .fetch_all(db.pool())
                .await
                .unwrap();
        assert_eq!(
            rows,
            vec![
                ("hidden-live".into(), true),
                ("cli-input".into(), false),
                ("cli-answer".into(), false)
            ]
        );
        AgentInstance::Acp(Arc::new(manager)).kill_and_wait(None).await;
    }
}

/// tests/fixtures/aelix-context-controls.json in aelix-studio.
const PASTED: &str =
    "[Assistant Rules]\nExample configuration for discussion.\n[/Assistant Rules]\n\n/compact example notes";

/// Load a session whose native transcript is `stored`, after the user sent
/// `submitted` in Studio. Return the texts that the conversation then shows.
async fn shown_after_replay(submitted: &[&str], stored: &[(&str, &str)]) -> Vec<String> {
    use aionui_db::{IConversationRepository, SqliteConversationRepository, models::MessageRow};

    let (temp, registry, sync, db) = setup_with_db().await;
    sync.repo()
        .update_session_id_for_user(USER, CONVERSATION, SESSION)
        .await
        .unwrap();
    std::fs::write(
        temp.path().join("load.txt.replay.json"),
        serde_json::to_string(stored).unwrap(),
    )
    .unwrap();
    let repo = Arc::new(SqliteConversationRepository::new(db.pool().clone()));
    for (index, text) in submitted.iter().enumerate() {
        repo.insert_message(
            USER,
            &MessageRow {
                id: format!("submitted-{index}"),
                conversation_id: CONVERSATION.into(),
                msg_id: Some(format!("submitted-{index}")),
                r#type: "text".into(),
                content: serde_json::json!({ "content": text }).to_string(),
                position: Some("right".into()),
                status: Some("finish".into()),
                hidden: false,
                created_at: index as i64 + 1,
                backend_turn_id: None,
            },
        )
        .await
        .unwrap();
    }

    let mut loads = Vec::new();
    for _ in 0..2 {
        let (manager, domain_rx) = build_session(
            temp.path(),
            &registry,
            &sync,
            "aelix-acp",
            "load.txt",
            "transcript-file",
        )
        .await;
        let manager = manager.with_conversation_repository(Some(repo.clone()));
        sync.attach(USER.into(), CONVERSATION.into(), domain_rx).await;
        manager.warmup_session().await.unwrap();
        AgentInstance::Acp(Arc::new(manager)).kill_and_wait(None).await;
        let rows: Vec<String> = sqlx::query_scalar(
            "SELECT json_extract(content, '$.content') FROM messages
             WHERE acp_transcript_source = 'native' ORDER BY created_at, id",
        )
        .fetch_all(db.pool())
        .await
        .unwrap();
        loads.push(rows);
        // An earlier release showed the first prompt as native stored it.
        sqlx::query("UPDATE messages SET content = ? WHERE acp_native_entry_id = '1'")
            .bind(serde_json::json!({ "content": stored[0].1 }).to_string())
            .execute(db.pool())
            .await
            .unwrap();
    }
    assert_eq!(loads[0], loads[1], "the next load must repair a row stored earlier");
    loads.remove(0)
}

#[tokio::test]
async fn a_replay_shows_the_first_prompt_without_the_rules_the_host_added() {
    let prompt = format!("{RULES}\n\nCompare the two reports");
    let from_the_cli = format!("{RULES}\n\nPasted in the terminal");
    let shown = shown_after_replay(
        &["Compare the two reports", PASTED],
        &[
            ("user_message_chunk", &prompt),
            ("agent_message_chunk", "Done"),
            ("user_message_chunk", PASTED),
            ("user_message_chunk", &from_the_cli),
        ],
    )
    .await;
    assert_eq!(shown, ["Compare the two reports", "Done", PASTED, &from_the_cli]);
}

#[tokio::test]
async fn a_replay_keeps_the_rules_text_that_the_user_sent() {
    // Copied from an earlier display, into a session that never had it injected.
    let copied = format!("{RULES}\n\nWhy do I see this?");
    let shown = shown_after_replay(&[&copied], &[("user_message_chunk", &copied)]).await;
    assert_eq!(shown, [copied]);
}
