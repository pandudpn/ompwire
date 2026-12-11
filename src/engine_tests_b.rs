
    // ------------------------------------------------------------ quiet notice

    fn quiet_config(dir: &Path, seconds: f64, timeout: f64) -> Config {
        let mut config = test_config(dir);
        config.set("stream", "quiet_minutes", json!(seconds));
        config.set("approval", "timeout", json!(timeout));
        config
    }

    #[tokio::test]
    async fn quiet_notice_fires_during_silence_with_last_action() {
        let box_ = sandbox();
        let surface = FakeSurface::new();
        let client = ScriptClient::scripted(vec![
            tool_call("c1", "running tests", None, "pytest -q && echo <done>"),
            message("done"),
        ]);
        *client.delays.lock().unwrap() = vec![0.3, 1.6];
        let agent = ChatAgent::new(quiet_config(&box_.dir, 0.01, 30.0), "quiet", surface.clone()).unwrap();
        client.attach(&agent);
        agent.set_client(Some(client));
        agent.set_session_id("s");
        agent.ask("halo", &[], 0, None).await.unwrap();
        let notices = surface.bodies(PostKind::Notice);
        assert!(!notices.is_empty(), "{notices:?}");
        assert!(notices[0].contains("pytest -q &amp;&amp; echo &lt;done&gt;"), "{}", notices[0]);
        assert!(!notices[0].replace("&amp;", "").replace("&lt;", "").replace("&gt;", "").contains('&'));
    }

    #[tokio::test]
    async fn quiet_notice_stays_silent_while_frames_flow() {
        let box_ = sandbox();
        let surface = FakeSurface::new();
        let client = ScriptClient::scripted(vec![
            tool_call("c1", "step", None, ""),
            tool_progress("c1", "step", "in_progress"),
            tool_progress("c1", "step", "in_progress"),
            message("done"),
        ]);
        *client.pause.lock().unwrap() = 0.05;
        let agent = ChatAgent::new(quiet_config(&box_.dir, 0.01, 30.0), "busy", surface.clone()).unwrap();
        client.attach(&agent);
        agent.set_client(Some(client));
        agent.set_session_id("s");
        agent.ask("halo", &[], 0, None).await.unwrap();
        let notices = surface.bodies(PostKind::Notice);
        assert!(notices.is_empty(), "{notices:?}");
    }

    #[tokio::test]
    async fn the_quiet_notice_is_a_heartbeat_that_keeps_reporting() {
        let box_ = sandbox();
        let surface = FakeSurface::new();
        let client = ScriptClient::scripted(vec![tool_call("c1", "waiting", None, ""), message("done")]);
        *client.delays.lock().unwrap() = vec![0.0, 2.4];
        let agent = ChatAgent::new(quiet_config(&box_.dir, 0.01, 30.0), "stretch", surface.clone()).unwrap();
        client.attach(&agent);
        agent.set_client(Some(client));
        agent.set_session_id("s");
        agent.ask("halo", &[], 0, None).await.unwrap();
        let notices = surface.bodies(PostKind::Notice);
        assert!(notices.len() >= 2, "{notices:?}");
        assert!(notices.iter().all(|notice| notice.contains("tool")), "{notices:?}");
        assert_ne!(notices[0], *notices.last().unwrap());
    }

    type Tap = Box<dyn Fn(Arc<ChatAgent>) -> Pin<Box<dyn Future<Output = ()> + Send>> + Send + Sync>;

    fn tap_option(index: usize) -> Tap {
        Box::new(move |agent: Arc<ChatAgent>| {
            Box::pin(async move {
                agent.answer_ask(None, Some(index), false).await.unwrap();
            })
        })
    }

    fn tap_text(text: &'static str) -> Tap {
        Box::new(move |agent: Arc<ChatAgent>| {
            Box::pin(async move {
                agent.answer_ask(Some(text), None, false).await.unwrap();
            })
        })
    }

    fn tap_skip() -> Tap {
        Box::new(|agent: Arc<ChatAgent>| {
            Box::pin(async move {
                agent.answer_ask(None, None, true).await.unwrap();
            })
        })
    }

    fn default_questions() -> Value {
        json!([{"id": "q1", "question": "which one?",
                "options": [{"label": "alpha"}, {"label": "beta"}]}])
    }

    /// One turn whose ask is answered by `tap` once the card shows.
    async fn run_ask(
        dir: &Path,
        questions: Value,
        timeout: f64,
        tap: Tap,
    ) -> (Vec<Option<Value>>, Arc<FakeSurface>) {
        let surface = FakeSurface::new();
        let client = Arc::new(ScriptClient::default());
        *client.dialogs.lock().unwrap() = vec![json!({"method": "ask", "questions": questions})];
        let agent = ChatAgent::new(quiet_config(dir, 5.0, timeout), "test", surface.clone()).unwrap();
        client.attach(&agent);
        agent.set_client(Some(client.clone()));
        agent.set_session_id("s");
        let answerer = tokio::spawn({
            let agent = agent.clone();
            async move {
                for _ in 0..500 {
                    if agent.pending_ask().is_some() {
                        break;
                    }
                    tokio::time::sleep(Duration::from_millis(5)).await;
                }
                // the card is offered on the loop; let it land
                tokio::time::sleep(Duration::from_millis(20)).await;
                tap(agent).await;
            }
        });
        agent.ask("choose", &[], 0, None).await.unwrap();
        answerer.await.unwrap();
        settle(&agent).await;
        let bodies = client.bodies.lock().unwrap().clone();
        (bodies, surface)
    }

    #[tokio::test]
    async fn ask_answered_by_option_sends_selected_option() {
        let box_ = sandbox();
        let (bodies, surface) = run_ask(&box_.dir, default_questions(), 2.0, tap_option(1)).await;
        assert_eq!(
            bodies,
            vec![Some(json!({"answers": [{"id": "q1", "selectedOptions": ["beta"]}]}))]
        );
        let cards = surface.options.lock().unwrap().clone();
        assert_eq!(cards[0].0, vec!["alpha".to_string(), "beta".to_string()]);
        assert_eq!(cards[0].1, "which one?");
        assert!(!surface.retired.lock().unwrap().is_empty(), "the card must be retired");
    }

    #[tokio::test]
    async fn ask_answered_by_free_text_sends_custom_input() {
        let box_ = sandbox();
        let (bodies, _surface) = run_ask(&box_.dir, default_questions(), 2.0, tap_text("lain saja")).await;
        assert_eq!(
            bodies,
            vec![Some(json!({"answers": [{"id": "q1", "selectedOptions": [],
                                           "customInput": "lain saja"}]}))]
        );
    }

    #[tokio::test]
    async fn ask_skipped_takes_the_recommended_option_and_keeps_the_turn() {
        // Measured on omp 18.12.6: a bare `cancelled` aborts the whole turn, while `cancelled` +
        // `timedOut` makes omp answer with the recommended option and carry on.
        let box_ = sandbox();
        let (bodies, _surface) = run_ask(&box_.dir, default_questions(), 2.0, tap_skip()).await;
        assert_eq!(bodies, vec![Some(json!({"cancelled": true, "timedOut": true}))]);
    }

    #[tokio::test]
    async fn ask_timed_out_reports_timedout() {
        let box_ = sandbox();
        let surface = FakeSurface::new();
        let client = Arc::new(ScriptClient::default());
        *client.dialogs.lock().unwrap() = vec![json!({"method": "ask", "questions": default_questions()})];
        let agent = AgentChatBuilder::new(&box_.dir, surface.clone(), client.clone())
            .timeout(0.4)
            .build();
        agent.ask("choose", &[], 0, None).await.unwrap();
        let bodies = client.bodies.lock().unwrap().clone();
        assert_eq!(bodies, vec![Some(json!({"cancelled": true, "timedOut": true}))]);
        assert!(!surface.retired.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn multi_question_ask_answers_each_in_order() {
        // Answer question one, then question two's card shows and is answered too.
        let box_ = sandbox();
        let surface = FakeSurface::new();
        let client = Arc::new(ScriptClient::default());
        let questions = json!([
            {"id": "q1", "question": "first?", "options": [{"label": "alpha"}]},
            {"id": "q2", "question": "second?", "options": [{"label": "beta"}]},
        ]);
        *client.dialogs.lock().unwrap() = vec![json!({"method": "ask", "questions": questions})];
        let agent = ChatAgent::new(quiet_config(&box_.dir, 5.0, 2.0), "test", surface.clone()).unwrap();
        client.attach(&agent);
        agent.set_client(Some(client.clone()));
        agent.set_session_id("s");
        let answerer = tokio::spawn({
            let agent = agent.clone();
            async move {
                for _ in 0..500 {
                    if agent.pending_ask().is_some() {
                        break;
                    }
                    tokio::time::sleep(Duration::from_millis(5)).await;
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
                agent.answer_ask(None, Some(0), false).await.unwrap();
                for _ in 0..200 {
                    let pending = agent.pending_ask();
                    if pending.map(|ask| ask.index) == Some(1) {
                        agent.answer_ask(Some("teks kedua"), None, false).await.unwrap();
                        return;
                    }
                    tokio::time::sleep(Duration::from_millis(5)).await;
                }
            }
        });
        agent.ask("choose", &[], 0, None).await.unwrap();
        answerer.await.unwrap();
        let bodies = client.bodies.lock().unwrap().clone();
        assert_eq!(
            bodies,
            vec![Some(json!({"answers": [
                {"id": "q1", "selectedOptions": ["alpha"]},
                {"id": "q2", "selectedOptions": [], "customInput": "teks kedua"},
            ]}))]
        );
    }

    // ----------------------------------------------------------- ask form fields

    const TARGET_OPTIONS: [&str; 3] = ["ompwire", "clone", "Other (type your own)"];

    fn target_field() -> Value {
        json!({"method": "select", "title": "Target", "options": TARGET_OPTIONS})
    }

    /// Answer each card with the next of `answers`: an int taps an option, a str is typed, None
    /// skips. Returns (bodies, surface).
    async fn run_fields(
        dir: &Path,
        frames: Vec<Value>,
        answers: Vec<Option<Value>>,
    ) -> (Vec<Option<Value>>, Arc<FakeSurface>) {
        let surface = FakeSurface::new();
        let client = Arc::new(ScriptClient::default());
        *client.dialogs.lock().unwrap() = frames;
        let agent = ChatAgent::new(quiet_config(dir, 5.0, 2.0), "test", surface.clone()).unwrap();
        client.attach(&agent);
        agent.set_client(Some(client.clone()));
        agent.set_session_id("s");
        let answerer = tokio::spawn({
            let agent = agent.clone();
            async move {
                for answer in answers {
                    // wait for a card nobody has answered yet
                    for _ in 0..500 {
                        if agent.pending_ask().is_some() {
                            break;
                        }
                        tokio::time::sleep(Duration::from_millis(5)).await;
                    }
                    tokio::time::sleep(Duration::from_millis(20)).await;
                    match answer {
                        None => {
                            agent.answer_ask(None, None, true).await.unwrap();
                        }
                        Some(Value::Number(number)) => {
                            let index = number.as_u64().unwrap_or(0) as usize;
                            agent.answer_ask(None, Some(index), false).await.unwrap();
                        }
                        Some(Value::String(text)) => {
                            agent.answer_ask(Some(&text), None, false).await.unwrap();
                        }
                        _ => {}
                    }
                    // let the next field's card open
                    tokio::time::sleep(Duration::from_millis(20)).await;
                }
            }
        });
        agent.ask("choose", &[], 0, None).await.unwrap();
        answerer.await.unwrap();
        let bodies = client.bodies.lock().unwrap().clone();
        (bodies, surface)
    }

    #[tokio::test]
    async fn a_form_radio_group_reaches_the_chat_instead_of_failing_the_ask() {
        // omp 18.19 sends the ask tool's form as a plain `select` per field. It used to be cancelled
        // on sight, and omp then failed the ask as "cancelled by the user".
        let box_ = sandbox();
        let (bodies, surface) = run_fields(&box_.dir, vec![target_field()], vec![Some(json!(1))]).await;
        assert_eq!(bodies, vec![Some(json!({"value": "clone"}))]);
        let cards = surface.options.lock().unwrap().clone();
        assert_eq!(
            cards[0].0,
            vec!["ompwire".to_string(), "clone".to_string()],
            "omp's own Other option is the card's Other button, not a second one"
        );
        assert_eq!(cards[0].1, "Target");
    }

    #[tokio::test]
    async fn text_typed_on_a_form_group_answers_through_omps_other_option() {
        let box_ = sandbox();
        let (bodies, _surface) =
            run_fields(&box_.dir, vec![target_field()], vec![Some(json!("game anak"))]).await;
        assert_eq!(
            bodies,
            vec![
                Some(json!({"value": "Other (type your own)"})),
                Some(json!({"value": "game anak"})),
            ]
        );
    }

    #[tokio::test]
    async fn text_that_names_an_option_picks_it() {
        let box_ = sandbox();
        let (bodies, _surface) = run_fields(&box_.dir, vec![target_field()], vec![Some(json!("Clone "))]).await;
        assert_eq!(bodies, vec![Some(json!({"value": "clone"}))]);
    }

    #[tokio::test]
    async fn skipping_a_form_field_keeps_the_turn() {
        let box_ = sandbox();
        let (bodies, _surface) = run_fields(&box_.dir, vec![target_field()], vec![None]).await;
        assert_eq!(bodies, vec![Some(json!({"cancelled": true, "timedOut": true}))]);
    }

    #[tokio::test]
    async fn form_text_fields_take_the_typed_answer() {
        let box_ = sandbox();
        let frames = vec![
            json!({"method": "input", "title": "Lifetime (days)"}),
            json!({"method": "editor", "title": "Notes", "prefill": "draft"}),
        ];
        let (bodies, surface) = run_fields(
            &box_.dir,
            frames,
            vec![Some(json!("30")), Some(json!("rewrite it"))],
        )
        .await;
        assert_eq!(
            bodies,
            vec![Some(json!({"value": "30"})), Some(json!({"value": "rewrite it"}))]
        );
        let cards = surface.options.lock().unwrap().clone();
        assert!(cards[0].0.is_empty());
        assert_eq!(cards[0].1, "Lifetime (days)");
    }

    #[tokio::test]
    async fn skipping_a_form_editor_keeps_its_prefill() {
        // omp's editor dialog has no timeout path: any cancel would end the ask.
        let box_ = sandbox();
        let frames = vec![json!({"method": "editor", "title": "Notes", "prefill": "draft"})];
        let (bodies, _surface) = run_fields(&box_.dir, frames, vec![None]).await;
        assert_eq!(bodies, vec![Some(json!({"value": "draft"}))]);
    }

    #[tokio::test]
    async fn an_approval_select_still_goes_to_the_approval_path() {
        let box_ = sandbox();
        let surface = FakeSurface::new();
        let client = Arc::new(ScriptClient::default());
        let mut config = test_config(&box_.dir);
        config.set("approval", "timeout", json!(2.0));
        let agent = ChatAgent::new(config, "test", surface.clone()).unwrap();
        client.attach(&agent);
        agent.set_client(Some(client));
        agent.set_session_id("s");
        let answerer = tokio::spawn({
            let agent = agent.clone();
            let surface = surface.clone();
            async move {
                for _ in 0..400 {
                    if !surface.permissions.lock().unwrap().is_empty() {
                        break;
                    }
                    tokio::time::sleep(Duration::from_millis(5)).await;
                }
                let token = surface.permissions.lock().unwrap()[0].0.clone();
                let label = agent.answer_permission(&token, 1).await;
                assert_eq!(label, Some("⛔ Deny".to_string()));
            }
        });
        let frame = json!({"method": "select", "title": "Allow tool: bash",
                           "options": ["Approve", "Deny"]});
        let answer = agent.on_dialog(frame).await;
        answerer.await.unwrap();
        assert_eq!(answer, Some(json!({"value": "Deny"})));
        assert!(surface.options.lock().unwrap().is_empty(), "the ask card path was not taken");
    }

    #[tokio::test]
    async fn follow_up_when_idle_reports_prompt_required() {
        let box_ = sandbox();
        let surface = FakeSurface::new();
        let client = ScriptClient::default();
        let agent = build(&box_.dir, surface, Arc::new(client));
        assert_eq!(
            agent.follow_up("nanti", &[]).await,
            ("promptRequired".to_string(), String::new())
        );
    }

    #[tokio::test]
    async fn a_retry_event_shows_in_a_verbose_chat_in_order() {
        let box_ = sandbox();
        let (surface, _client) = render(
            &box_.dir,
            vec![message("sebentar"), retry_event(), message("selesai")],
            false,
            true,
        )
        .await;
        let notices = surface.bodies(PostKind::Notice);
        assert_eq!(notices, vec!["🔁 retry 2/3 in 5s · boom".to_string()]);
        let posted = surface.posted.lock().unwrap().clone();
        let notice_at = posted
            .iter()
            .position(|(_, body)| body.contains("retry 2/3"))
            .expect("the retry notice");
        assert!(notice_at > 0, "the notice lands after the text before it");
    }

    #[tokio::test]
    async fn a_retry_event_is_silent_in_a_quiet_chat() {
        let box_ = sandbox();
        let (surface, _client) = render(
            &box_.dir,
            vec![message("sebentar"), retry_event(), message("selesai")],
            false,
            false,
        )
        .await;
        assert!(!surface.everything().iter().any(|body| body.contains("retry")));
    }

    #[tokio::test]
    async fn an_advisor_note_shows_in_order_between_the_text_around_it() {
        let box_ = sandbox();
        let (surface, _client) = render(
            &box_.dir,
            vec![
                message("sebentar"),
                advice("concern", "the 400 is from your own <probe>"),
                message("selesai"),
            ],
            false,
            true,
        )
        .await;
        let posted = surface.posted.lock().unwrap().clone();
        let card = posted
            .iter()
            .position(|(kind, _)| *kind == PostKind::Advisor)
            .expect("an advisor card");
        assert!(card > 0 && card < posted.len() - 1, "{posted:?}");
        let notes = surface.advisors.lock().unwrap().clone();
        assert_eq!(notes[0][0].severity, "concern");
        assert_eq!(notes[0][0].note, "the 400 is from your own <probe>");
    }

    #[tokio::test]
    async fn advisor_off_hides_the_notes() {
        let box_ = sandbox();
        let surface = FakeSurface::new();
        let client = ScriptClient::scripted(vec![message("ok"), advice("nit", "x")]);
        let agent = build(&box_.dir, surface.clone(), client);
        agent.set_display(Display::Verbose, true);
        agent.set_display(Display::Advisor, false);
        agent.ask("halo", &[], 0, None).await.unwrap();
        settle(&agent).await;
        assert!(surface.advisors.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn a_skill_change_names_the_action_and_the_skill() {
        let box_ = sandbox();
        let (surface, _client) = render(
            &box_.dir,
            vec![
                Update {
                    kind: "tool_call".into(),
                    session_id: "s".into(),
                    raw: json!({"toolCallId": "t1", "toolName": "manage_skill", "kind": "manage_skill",
                                "title": "Recording the deploy findings",
                                "rawInput": {"action": "update", "name": "superset-embed", "body": "..."},
                                "status": "in_progress"}),
                },
                Update {
                    kind: "tool_call_update".into(),
                    session_id: "s".into(),
                    raw: json!({"toolCallId": "t1", "toolName": "manage_skill", "status": "completed",
                                "rawOutput": {"content": [{"type": "text", "text": "Updated managed skill"}]}}),
                },
                message("done"),
            ],
            false,
            true,
        )
        .await;
        let traces = surface.traces.lock().unwrap().clone();
        let skill = traces
            .iter()
            .find(|trace| trace.tool == "manage_skill")
            .expect("a skill trace");
        assert_eq!(skill.command, "update superset-embed");
    }

    #[tokio::test]
    async fn btw_updates_never_reach_the_turn_renderer() {
        let box_ = sandbox();
        let (surface, _client) = render(
            &box_.dir,
            vec![
                message("jawaban"),
                Update {
                    kind: "btw".into(),
                    session_id: "s".into(),
                    raw: json!({"type": "btw_record",
                                "record": {"id": "r1", "status": "complete", "answer": "side answer"}}),
                },
            ],
            false,
            true,
        )
        .await;
        assert!(!surface.everything().iter().any(|body| body.contains("side answer")));
    }

    #[tokio::test]
    async fn btw_waits_for_the_final_record_not_the_running_one() {
        // omp sends btw_record twice: `running` with an empty answer, then `complete`.
        let box_ = sandbox();
        let surface = FakeSurface::new();
        let client = Arc::new(ScriptClient::default());
        let agent = build(&box_.dir, surface, client.clone());
        let emitter = {
            let client = client.clone();
            async move {
                tokio::time::sleep(Duration::from_millis(50)).await;
                client
                    .emit(Update {
                        kind: "btw".into(),
                        session_id: "s".into(),
                        raw: json!({"type": "btw_record",
                                    "record": {"id": "r1", "status": "complete", "answer": "Four"}}),
                    })
                    .await;
            }
        };
        client
            .emit(Update {
                kind: "btw".into(),
                session_id: "s".into(),
                raw: json!({"type": "btw_record",
                            "record": {"id": "r1", "status": "running", "answer": ""}}),
            })
            .await;
        let (answer, ()) = tokio::join!(agent.btw("2+2?"), emitter);
        assert_eq!(answer.unwrap(), "Four");
    }

    /// Builds a chat whose client, timeout and display are set the way a test needs.
    struct AgentChatBuilder {
        config: Config,
        surface: Arc<FakeSurface>,
        client: Arc<ScriptClient>,
        verbose: bool,
    }

    impl AgentChatBuilder {
        fn new(dir: &Path, surface: Arc<FakeSurface>, client: Arc<ScriptClient>) -> AgentChatBuilder {
            AgentChatBuilder {
                config: test_config(dir),
                surface,
                client,
                verbose: true,
            }
        }

        fn timeout(mut self, seconds: f64) -> AgentChatBuilder {
            self.config.set("approval", "timeout", json!(seconds));
            self
        }

        fn build(self) -> Arc<ChatAgent> {
            let agent = ChatAgent::new(self.config, "test", self.surface).unwrap();
            self.client.attach(&agent);
            agent.set_client(Some(self.client));
            agent.set_session_id("s");
            agent.set_display(Display::Verbose, self.verbose);
            agent
        }
    }
