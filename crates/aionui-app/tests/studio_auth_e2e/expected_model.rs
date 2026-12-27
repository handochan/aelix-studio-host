//! Host #68: a prompt runs on the model the user picked, or it is not sent.

use super::*;

const PICKED: &str = "fixture/picked";
const DEFAULT: &str = "fixture/default";

struct Chat {
    dir: tempfile::TempDir,
    host: StudioHost,
    id: String,
    root: String,
}

impl Chat {
    /// A conversation whose user picked `PICKED` on a worker that has just gone.
    /// The next worker starts on `DEFAULT`.
    async fn with_replaced_worker(extra: Value) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let db = fixture(dir.path()).await;
        let script = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/acp_model_choice.py");
        std::fs::copy(script, dir.path().join("launch.py")).unwrap();
        next_worker(dir.path(), DEFAULT, &[DEFAULT, PICKED]);
        let host = start_relay_host(dir.path(), db).await;
        let mut body = json!({"type":"acp", "name":"Model choice", "extra":{
            "agent_id":"builtin-aelix", "backend":"aelix", "workspace":dir.path(), "custom_workspace":true
        }});
        body["extra"]
            .as_object_mut()
            .unwrap()
            .extend(extra.as_object().unwrap().clone());
        let created = host
            .client
            .post(format!("{}/api/conversations", host.url))
            .header(PRIVATE_HEADER, FIXTURE_TOKEN)
            .json(&body);
        let created = read(created.send().await.unwrap(), StatusCode::CREATED).await;
        let id = created["data"]["id"].as_str().unwrap().to_owned();
        let root = format!("{}/api/conversations/{id}", host.url);
        let chat = Self { dir, host, id, root };
        chat.pick().await;
        chat.host.tasks.kill_and_wait(&chat.id, None).await;
        chat
    }

    fn request(&self, method: reqwest::Method, path: &str) -> reqwest::RequestBuilder {
        self.host
            .client
            .request(method, format!("{}{path}", self.root))
            .header(PRIVATE_HEADER, FIXTURE_TOKEN)
    }

    async fn pick(&self) {
        let ensure = self.request(reqwest::Method::POST, "/runtime/ensure");
        read(ensure.send().await.unwrap(), StatusCode::OK).await;
        let pick = self
            .request(reqwest::Method::PUT, "/config-options/model")
            .json(&json!({"value": PICKED}));
        let picked = read(pick.send().await.unwrap(), StatusCode::OK).await;
        assert_eq!(picked["data"]["confirmation"], "observed", "{picked}");
    }

    /// Send a message, wait for its turn to end, and return the error tips.
    async fn send(&self, mut body: Value) -> Vec<Value> {
        body["content"] = json!("Fixture prompt");
        let send = self.request(reqwest::Method::POST, "/messages").json(&body);
        read(send.send().await.unwrap(), StatusCode::ACCEPTED).await;
        tokio::time::timeout(Duration::from_secs(30), async {
            loop {
                let detail = self.request(reqwest::Method::GET, "").send().await.unwrap();
                if read(detail, StatusCode::OK).await["data"]["runtime"]["is_processing"] == false {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .expect("the turn ends");
        let history = self.request(reqwest::Method::GET, "/messages").send().await.unwrap();
        read(history, StatusCode::OK).await["data"]["items"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|row| row["type"] == "tips" && row["content"]["type"] == "error")
            .map(|row| row["content"].clone())
            .collect()
    }

    /// The model each prompt ran on, in the order the peer received them.
    fn prompted_models(&self) -> Vec<String> {
        std::fs::read_to_string(self.dir.path().join("prompts"))
            .unwrap_or_default()
            .lines()
            .map(|line| serde_json::from_str::<(String, String)>(line).unwrap().0)
            .collect()
    }
}

fn worker(current: &str, offered: &[&str]) -> String {
    json!({"current": current, "offered": offered}).to_string()
}

fn next_worker(dir: &Path, current: &str, offered: &[&str]) {
    std::fs::write(dir.join("models.json"), worker(current, offered)).unwrap();
}

#[tokio::test]
async fn a_replacement_worker_runs_the_turn_on_the_expected_model() {
    let chat = Chat::with_replaced_worker(json!({})).await;
    let errors = chat.send(json!({"expected_model": PICKED})).await;
    assert_eq!(chat.prompted_models(), [PICKED]);
    assert!(errors.is_empty(), "{errors:?}");
}

#[tokio::test]
async fn an_automatic_resend_runs_on_the_expected_model() {
    let chat = Chat::with_replaced_worker(json!({})).await;
    next_worker(chat.dir.path(), PICKED, &[DEFAULT, PICKED]);
    let replacement = worker(DEFAULT, &[DEFAULT, PICKED]);
    std::fs::write(chat.dir.path().join("replacement.json"), replacement).unwrap();
    let errors = chat.send(json!({"expected_model": PICKED})).await;
    assert_eq!(chat.prompted_models(), [PICKED, PICKED]);
    assert!(errors.is_empty(), "{errors:?}");
}

/// Studio main records the pick in the conversation until the first prompt is
/// accepted, and sends that prompt without a model.
#[tokio::test]
async fn the_first_prompt_expects_the_model_studio_recorded() {
    let chat = Chat::with_replaced_worker(json!({"studio_initial_model": PICKED})).await;
    let errors = chat.send(json!({})).await;
    assert_eq!(chat.prompted_models(), [PICKED]);
    assert!(errors.is_empty(), "{errors:?}");
}

#[tokio::test]
async fn an_unconfirmed_model_refuses_the_turn_before_the_prompt() {
    let chat = Chat::with_replaced_worker(json!({})).await;
    let dir = chat.dir.path().to_owned();
    // The peer fails the selection, no longer offers the model, or has none.
    for (refuse, current, offered) in [
        (true, DEFAULT, &[DEFAULT, PICKED][..]),
        (false, DEFAULT, &[DEFAULT][..]),
        (false, "", &[DEFAULT][..]),
        (false, "", &[][..]),
    ] {
        next_worker(&dir, current, offered);
        if refuse {
            std::fs::write(dir.join("refuse-selection"), "").unwrap();
        }
        let errors = chat.send(json!({"expected_model": PICKED})).await;
        assert_eq!(chat.prompted_models(), [""; 0], "{current:?} {offered:?}");
        // The shape of ACP's own refusal, which Studio already localizes.
        let error = &errors.last().expect("a refusal in history")["error"];
        assert_eq!(error["code"], "USER_AGENT_OPERATION_REFUSED", "{errors:?}");
        assert_eq!(error["protocol_code"], -32004);
        assert_eq!(error["retryable"], false);
        let refusal = json!({"kind":"model_selection_required", "configId":"model",
                             "availableModels":offered.len(), "retryable":false});
        assert_eq!(error["data"], refusal);
        let _ = std::fs::remove_file(dir.join("refuse-selection"));
        chat.host.tasks.kill_and_wait(&chat.id, None).await;
    }
}
