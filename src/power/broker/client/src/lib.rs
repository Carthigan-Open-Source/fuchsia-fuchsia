// Copyright 2023 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.
use anyhow::Result;
use fidl::endpoints::{ClientEnd, ServerEnd, create_proxy};
use fidl_fuchsia_power_broker as fbroker;
use fuchsia_inspect::{self, Property};
use futures::TryStreamExt;
use futures::future::LocalBoxFuture;
use zx::Rights;

/// A well-known set of PowerLevels to be specified as the valid_levels for a
/// power element. This is the set of levels in fbroker::BinaryPowerLevel.
pub const BINARY_POWER_LEVELS: [fbroker::PowerLevel; 2] = [
    fbroker::BinaryPowerLevel::Off.into_primitive(),
    fbroker::BinaryPowerLevel::On.into_primitive(),
];

pub struct PowerElementContext {
    pub element_control: fbroker::ElementControlProxy,
    assertive_dependency_token: Option<fbroker::DependencyToken>,
    name: String,
    initial_level: fbroker::PowerLevel,
}

impl PowerElementContext {
    pub fn builder<'a>(
        topology: &'a fbroker::TopologyProxy,
        element_name: &'a str,
        valid_levels: &'a [fbroker::PowerLevel],
        element_runner_client: ClientEnd<fbroker::ElementRunnerMarker>,
    ) -> PowerElementContextBuilder<'a> {
        PowerElementContextBuilder::new(topology, element_name, valid_levels, element_runner_client)
    }

    pub fn assertive_dependency_token(&self) -> Option<fbroker::DependencyToken> {
        self.assertive_dependency_token.as_ref().and_then(|token| {
            Some(token.duplicate_handle(Rights::SAME_RIGHTS).expect("failed to duplicate token"))
        })
    }

    pub fn name(&self) -> &str {
        &self.name
    }

    /// Runs a procedure that calls an update function when the required power level changes.
    ///
    /// The power element's power level is expected to be updated in `update_fn`, if supplied.
    pub async fn run<'a>(
        &self,
        element_runner: ServerEnd<fbroker::ElementRunnerMarker>,
        inspect_node: Option<fuchsia_inspect::Node>,
        update_fn: Option<Box<dyn Fn(fbroker::PowerLevel) -> LocalBoxFuture<'a, ()> + 'a>>,
    ) {
        let mut stream = element_runner.into_stream();

        let mut last_required_level: fbroker::PowerLevel = self.initial_level;
        let power_level_node = inspect_node
            .as_ref()
            .map(|node| node.create_uint("power_level", last_required_level.into()));

        while let Ok(Some(request)) = stream.try_next().await {
            match request {
                fbroker::ElementRunnerRequest::SetLevel { level: required_level, responder } => {
                    log::debug!(
                        element_name:? = &self.name,
                        required_level:?,
                        last_required_level:?;
                        "PowerElementContext::run: new level requested"
                    );
                    if required_level != last_required_level {
                        if let Some(update_fn) = &update_fn {
                            update_fn(required_level).await;
                        }
                        if let Some(ref power_level_node) = power_level_node {
                            power_level_node.set(required_level.into());
                        }
                        last_required_level = required_level;
                    } else {
                        log::debug!(
                            element_name:? = &self.name,
                            required_level:?,
                            last_required_level:?;
                            "PowerElementContext::run: required level has not changed, skipping."
                        );
                    }
                    if let Some(err) = responder.send().err() {
                        log::warn!("PowerElementContext::run: SetLevel response failed: {err}");
                    }
                }
                fbroker::ElementRunnerRequest::_UnknownMethod { .. } => {}
            }
        }
    }
}

pub struct PowerElementContextBuilder<'a> {
    topology: &'a fbroker::TopologyProxy,
    element_name: &'a str,
    initial_current_level: fbroker::PowerLevel,
    element_runner_client: ClientEnd<fbroker::ElementRunnerMarker>,
    valid_levels: &'a [fbroker::PowerLevel],
    dependencies: Vec<fbroker::LevelDependency>,
    register_dependency_tokens: bool,
}

impl<'a> PowerElementContextBuilder<'a> {
    pub fn new(
        topology: &'a fbroker::TopologyProxy,
        element_name: &'a str,
        valid_levels: &'a [fbroker::PowerLevel],
        element_runner_client: ClientEnd<fbroker::ElementRunnerMarker>,
    ) -> Self {
        Self {
            topology,
            element_name,
            valid_levels,
            element_runner_client,
            initial_current_level: Default::default(),
            dependencies: Default::default(),
            register_dependency_tokens: true,
        }
    }

    pub fn initial_current_level(mut self, value: fbroker::PowerLevel) -> Self {
        self.initial_current_level = value;
        self
    }

    pub fn dependencies(mut self, value: Vec<fbroker::LevelDependency>) -> Self {
        self.dependencies = value;
        self
    }

    pub fn register_dependency_tokens(mut self, enable: bool) -> Self {
        self.register_dependency_tokens = enable;
        self
    }

    pub async fn build(self) -> Result<PowerElementContext> {
        let (element_control, element_control_server_end) =
            create_proxy::<fbroker::ElementControlMarker>();
        self.topology
            .add_element(fbroker::ElementSchema {
                element_name: Some(self.element_name.into()),
                initial_current_level: Some(self.initial_current_level),
                valid_levels: Some(self.valid_levels.to_vec()),
                dependencies: Some(self.dependencies),
                element_control: Some(element_control_server_end),
                element_runner: Some(self.element_runner_client),
                ..Default::default()
            })
            .await?
            .map_err(|d| anyhow::anyhow!("{d:?}"))?;

        let assertive_dependency_token = match self.register_dependency_tokens {
            true => {
                let token = fbroker::DependencyToken::create();
                let _ = element_control
                    .register_dependency_token(
                        token
                            .duplicate_handle(Rights::SAME_RIGHTS)
                            .expect("failed to duplicate token"),
                    )
                    .await?
                    .expect("register assertive dependency token");
                Some(token)
            }
            false => None,
        };

        Ok(PowerElementContext {
            element_control,
            assertive_dependency_token,
            name: self.element_name.to_string(),
            initial_level: self.initial_current_level,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use anyhow::Context as _;
    use diagnostics_assertions::assert_data_tree;
    use fidl::endpoints::create_endpoints;
    use fuchsia_async as fasync;
    use futures::channel::mpsc;
    use futures::{FutureExt, StreamExt};
    use power_broker_testing::{FakeElement, FakeTopology, RecordedLevelDependency};
    use std::cell::RefCell;
    use std::rc::Rc;

    struct TestElementFixture {
        // Keep the fake topology server and client proxy alive for the duration of the test.
        _topology_server: FakeTopology,
        _topology: fbroker::TopologyProxy,
        power_element: PowerElementContext,
        element_runner: ServerEnd<fbroker::ElementRunnerMarker>,
        fake_element: FakeElement,
    }

    impl TestElementFixture {
        async fn new(
            valid_levels: &[fbroker::PowerLevel],
            initial_level: fbroker::PowerLevel,
        ) -> Result<Self> {
            let (topology_server, topology) = FakeTopology::spawn();
            let (element_runner_client, element_runner) =
                create_endpoints::<fbroker::ElementRunnerMarker>();
            let power_element = PowerElementContext::builder(
                &topology,
                "test_element",
                valid_levels,
                element_runner_client,
            )
            .initial_current_level(initial_level)
            .build()
            .await
            .context("build PowerElementContext")?;
            let fake_element =
                topology_server.element("test_element").context("test_element registered")?;
            Ok(Self {
                _topology_server: topology_server,
                _topology: topology,
                power_element,
                element_runner,
                fake_element,
            })
        }
    }

    fn record_level_updates<'a>(
        tx: mpsc::Sender<fbroker::PowerLevel>,
    ) -> Box<dyn Fn(fbroker::PowerLevel) -> LocalBoxFuture<'a, ()> + 'a> {
        Box::new(move |power_level| {
            let mut tx = tx.clone();
            async move {
                tx.start_send(power_level).unwrap();
            }
            .boxed_local()
        })
    }

    #[fuchsia::test(allow_stalls = false)]
    async fn power_element_context_builder_registers_assertive_token() -> Result<()> {
        let (topology_server, topology) = FakeTopology::spawn();
        let (element_runner_client, _element_runner) =
            create_endpoints::<fbroker::ElementRunnerMarker>();

        let power_element = PowerElementContext::builder(
            &topology,
            "builder_element",
            &[0, 1, 2],
            element_runner_client,
        )
        .initial_current_level(2)
        .build()
        .await
        .context("build PowerElementContext")?;

        let fake_element =
            topology_server.element("builder_element").context("builder_element registered")?;
        assert_eq!(fake_element.initial_level(), Some(2));
        assert_eq!(fake_element.valid_levels(), &[0, 1, 2]);
        let token_koid = power_element
            .assertive_dependency_token()
            .context("default builder registers assertive token")?
            .koid()
            .context("token koid")?;
        let control = fake_element.control().context("element control registered")?;
        assert_eq!(control.registered_token_koids(), vec![token_koid]);
        assert_eq!(power_element.name(), "builder_element");
        Ok(())
    }

    #[fuchsia::test(allow_stalls = false)]
    async fn power_element_context_builder_forwards_dependencies() -> Result<()> {
        let (topology_server, topology) = FakeTopology::spawn();
        let dep_element = topology_server.add_simple_element("dependency", &BINARY_POWER_LEVELS, 0);
        let dep_token = dep_element.create_dependency_token();
        let dep_koid = dep_token.koid().context("dependency token koid")?;
        let (element_runner_client, _element_runner) =
            create_endpoints::<fbroker::ElementRunnerMarker>();

        let _power_element = PowerElementContext::builder(
            &topology,
            "dependent_element",
            &[0, 1, 2],
            element_runner_client,
        )
        .dependencies(vec![fbroker::LevelDependency {
            dependent_level: Some(2),
            requires_token: Some(dep_token),
            requires_level_by_preference: Some(vec![1]),
            remove_with_required_element: Some(true),
            ..Default::default()
        }])
        .build()
        .await
        .context("build PowerElementContext with dependencies")?;

        let fake_element =
            topology_server.element("dependent_element").context("dependent_element registered")?;
        assert_eq!(
            fake_element.dependencies(),
            vec![RecordedLevelDependency {
                dependent_level: 2,
                requires_token_koid: dep_koid,
                requires_level_by_preference: vec![1],
                remove_with_required_element: Some(true),
            }]
        );
        Ok(())
    }

    #[fuchsia::test(allow_stalls = false)]
    async fn power_element_context_builder_skips_token_when_disabled() -> Result<()> {
        let (topology_server, topology) = FakeTopology::spawn();
        let (element_runner_client, _element_runner) =
            create_endpoints::<fbroker::ElementRunnerMarker>();

        let power_element = PowerElementContext::builder(
            &topology,
            "no_token_element",
            &BINARY_POWER_LEVELS,
            element_runner_client,
        )
        .register_dependency_tokens(false)
        .build()
        .await
        .context("build PowerElementContext without token registration")?;

        assert!(power_element.assertive_dependency_token().is_none());
        let fake_element =
            topology_server.element("no_token_element").context("no_token_element registered")?;
        let control = fake_element.control().context("element control registered")?;
        assert!(control.registered_token_koids().is_empty());
        Ok(())
    }

    #[fuchsia::test(allow_stalls = false)]
    async fn power_element_context_builder_propagates_add_element_error() -> Result<()> {
        let (topology_server, topology) = FakeTopology::spawn();
        topology_server.set_add_element_error(Some(fbroker::AddElementError::Invalid));
        let (element_runner_client, _element_runner) =
            create_endpoints::<fbroker::ElementRunnerMarker>();

        let Err(err) = PowerElementContext::builder(
            &topology,
            "failing_element",
            &BINARY_POWER_LEVELS,
            element_runner_client,
        )
        .build()
        .await
        else {
            anyhow::bail!("expected AddElementError::Invalid");
        };

        assert!(format!("{err:#}").contains("Invalid"), "unexpected error: {err:#}");
        Ok(())
    }

    #[fuchsia::test(allow_stalls = false)]
    async fn power_element_context_run_passes_required_level_to_update_fn() -> Result<()> {
        let fixture = TestElementFixture::new(&[0, 1, 2], 0).await?;
        let (tx, rx) = mpsc::channel(5);
        let drive_task = fixture.fake_element.spawn_drive_levels_and_close([2, 1]);

        fixture
            .power_element
            .run(fixture.element_runner, None, Some(record_level_updates(tx)))
            .await;
        drive_task.await.context("drive levels [2, 1]")?;

        assert_eq!(rx.collect::<Vec<_>>().await, vec![2, 1]);
        Ok(())
    }

    #[fuchsia::test(allow_stalls = false)]
    async fn power_element_context_run_skips_update_on_same_level() -> Result<()> {
        let initial_level = 5;
        let fixture = TestElementFixture::new(&[1, 2, 3, initial_level], initial_level).await?;
        let (tx, rx) = mpsc::channel(5);
        let drive_task =
            fixture.fake_element.spawn_drive_levels_and_close([initial_level, 2, 2, 1, 1, 3]);

        fixture
            .power_element
            .run(fixture.element_runner, None, Some(record_level_updates(tx)))
            .await;
        drive_task.await.context("drive levels with duplicates and initial level")?;

        assert_eq!(rx.collect::<Vec<_>>().await, vec![2, 1, 3]);
        Ok(())
    }

    #[fuchsia::test(allow_stalls = false)]
    async fn power_element_context_run_updates_inspect_node() -> Result<()> {
        let inspector = fuchsia_inspect::Inspector::default();
        let TestElementFixture {
            _topology_server,
            _topology,
            power_element,
            element_runner,
            fake_element,
        } = TestElementFixture::new(&[0, 1, 2, 3, 4], 2).await?;
        let (mut tx, rx) = mpsc::channel(5);
        let (tx2, mut rx2) = mpsc::channel(5);
        let rx = Rc::new(RefCell::new(rx));

        let drive_task = fasync::Scope::current().compute({
            let fake_element = fake_element.clone();
            async move { fake_element.drive_levels([3, 0, 4, 1]).await }
        });
        let root = inspector.root().clone_weak();
        let run_task = fasync::Scope::current().compute_local(async move {
            power_element
                .run(
                    element_runner,
                    Some(root),
                    Some(Box::new(move |_| {
                        let rx = rx.clone();
                        let mut tx2 = tx2.clone();
                        async move {
                            tx2.start_send(()).unwrap();
                            rx.borrow_mut().next().await.unwrap();
                        }
                        .boxed_local()
                    })),
                )
                .await;
        });

        // The first communication hasn't updated the tree yet; initial_level is still shown.
        rx2.next().await.unwrap();
        assert_data_tree!(inspector, root: {
            power_level: 2u64
        });
        tx.start_send(()).unwrap();

        // Now that the update function has been called twice, the inspect tree
        // should show the first power level. This pattern continues.
        rx2.next().await.unwrap();
        assert_data_tree!(inspector, root: {
            power_level: 3u64
        });
        tx.start_send(()).unwrap();

        rx2.next().await.unwrap();
        assert_data_tree!(inspector, root: {
            power_level: 0u64
        });
        tx.start_send(()).unwrap();

        rx2.next().await.unwrap();
        assert_data_tree!(inspector, root: {
            power_level: 4u64
        });
        tx.start_send(()).unwrap();
        drop(tx);

        drive_task.await.context("drive levels [3, 0, 4, 1]")?;
        assert_data_tree!(inspector, root: {
            power_level: 1u64
        });

        fake_element.close_runner();
        run_task.await;
        assert_data_tree!(inspector, root: {});
        Ok(())
    }

    #[fuchsia::test(allow_stalls = false)]
    async fn power_element_context_run_updates_inspect_without_update_fn() -> Result<()> {
        let inspector = fuchsia_inspect::Inspector::default();
        let TestElementFixture {
            _topology_server,
            _topology,
            power_element,
            element_runner,
            fake_element,
        } = TestElementFixture::new(&[0, 1, 2], 0).await?;

        let root = inspector.root().clone_weak();
        let run_task = fasync::Scope::current().compute_local(async move {
            power_element.run(element_runner, Some(root), None).await;
        });

        fake_element.drive_levels([1, 1, 2]).await.context("drive levels [1, 1, 2]")?;
        assert_data_tree!(inspector, root: {
            power_level: 2u64
        });

        fake_element.close_runner();
        run_task.await;
        assert_data_tree!(inspector, root: {});
        Ok(())
    }
}
