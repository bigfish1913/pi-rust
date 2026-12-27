use super::*;

struct TaggedProvider {
    id: String,
    models: Vec<Model>,
}

#[async_trait::async_trait]
impl rpi_ai::Provider for TaggedProvider {
    fn id(&self) -> &str {
        &self.id
    }

    fn models(&self) -> &[Model] {
        &self.models
    }

    async fn stream_simple(
        &self,
        _model: &Model,
        _ctx: &rpi_ai::Context,
        _opts: &rpi_ai::SimpleStreamOptions,
    ) -> rpi_ai::AssistantMessageEventStream {
        panic!("the refresh contract tests only inspect configuration snapshots")
    }
}

fn generation(tag: &str) -> (Vec<Arc<dyn AiProvider>>, Model) {
    let model = Model::new("model", "Model", rpi_ai::Api::Faux, "acme", tag);
    let provider: Arc<dyn AiProvider> = Arc::new(TaggedProvider {
        id: "acme".into(),
        models: vec![model.clone()],
    });
    (vec![provider], model)
}

#[tokio::test]
async fn refresh_models_and_model_preserves_a_concurrent_model_choice() {
    let (models0, model0) = generation("gen0");
    let harness = Arc::new(
        AgentHarness::create(AgentHarnessOptions {
            model: model0.clone(),
            models: models0,
            ..Default::default()
        })
        .await
        .unwrap(),
    );

    let (models1, model1) = generation("gen1");
    assert_eq!(
        harness
            .refresh_models_and_model(&model0, models1, model1.clone())
            .await
            .unwrap(),
        ModelsRefreshOutcome::Published
    );
    assert_eq!(harness.lane("main").get_model().await.unwrap(), model1);

    // A model choice that lands after resolution wins over the refresh.
    harness.set_model(model0.clone()).await.unwrap();
    let (models2, model2) = generation("gen2");
    assert_eq!(
        harness
            .refresh_models_and_model(&model1, models2, model2.clone())
            .await
            .unwrap(),
        ModelsRefreshOutcome::ModelChanged
    );
    assert_eq!(harness.lane("main").get_model().await.unwrap(), model0);
    assert_eq!(
        harness.snapshot_config().unwrap().models[0].models()[0].base_url,
        "gen1",
        "a skipped swap must leave the provider registry untouched"
    );

    // A model whose provider is missing from the refreshed registry is rejected.
    let (_, model3) = generation("gen3");
    let (mismatched, _) = generation("gen4");
    assert!(harness
        .refresh_models_and_model(&model0, mismatched, model3.clone())
        .await
        .is_err());
    assert!(harness
        .refresh_models_and_model(&model0, Vec::new(), model3)
        .await
        .is_err());
    assert_eq!(harness.lane("main").get_model().await.unwrap(), model0);
    assert_eq!(
        harness.snapshot_config().unwrap().models[0].models()[0].base_url,
        "gen1"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn refresh_models_and_model_swaps_providers_and_model_atomically() {
    let (models0, model0) = generation("gen0");
    let harness = Arc::new(
        AgentHarness::create(AgentHarnessOptions {
            model: model0.clone(),
            models: models0,
            ..Default::default()
        })
        .await
        .unwrap(),
    );

    let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let (ready, started) = tokio::sync::oneshot::channel();
    let reader = {
        let harness = Arc::clone(&harness);
        let stop = Arc::clone(&stop);
        tokio::spawn(async move {
            let mut ready = Some(ready);
            let mut observations = 0usize;
            while !stop.load(Ordering::Relaxed) {
                let snap = harness.snapshot_config().unwrap();
                let provider = snap
                    .models
                    .iter()
                    .find(|provider| provider.id() == "acme")
                    .unwrap();
                assert_eq!(
                    snap.model.base_url,
                    provider.models()[0].base_url,
                    "an admitted run must never see a new provider list with an old model"
                );
                observations += 1;
                if let Some(ready) = ready.take() {
                    ready.send(()).unwrap();
                }
                tokio::task::yield_now().await;
            }
            observations
        })
    };

    started.await.unwrap();
    let mut current = model0;
    for n in 1..=200u32 {
        let (models, model) = generation(&format!("gen{n}"));
        assert_eq!(
            harness
                .refresh_models_and_model(&current, models, model.clone())
                .await
                .unwrap(),
            ModelsRefreshOutcome::Published
        );
        current = model;
        if n % 16 == 0 {
            tokio::task::yield_now().await;
        }
    }
    stop.store(true, Ordering::Relaxed);
    let observations = reader.await.unwrap();
    assert!(
        observations > 0,
        "the reader must observe the swapped state"
    );
}
