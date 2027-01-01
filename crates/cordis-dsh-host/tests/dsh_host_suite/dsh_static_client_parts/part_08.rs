    if verify_profile {
        let profile_dir = settings_profile_dir.as_ref().unwrap();
        fs::create_dir_all(profile_dir).expect("T071 stage profile: create directory");
        let profile_rows = {
            let theme = composition
                .rows()
                .iter()
                .find(|row| row.id() == "ui-theme")
                .expect("T072 ui-theme row");
            let mut row = json!({
                "id": theme.id(),
                "name": theme.module(),
            });
            if let Some(config) = theme.config() {
                row["config"] = config.clone();
            }
            let welcome = composition
                .rows()
                .iter()
                .find(|row| row.id() == "ui-settings-general")
                .expect("T072 ui-settings-general row");
            let mut rows = vec![
                row,
                json!({
                    "id": welcome.id(),
                    "name": welcome.module(),
                    "config": { "welcomeNoticeVersion": "2026-09-28.1" },
                }),
            ];
            if verify_settings_mutate {
                let jobs = composition
                    .rows()
                    .iter()
                    .find(|row| row.id() == "jobs")
                    .expect("T072 jobs row");
                rows.push(json!({
                    "id": jobs.id(),
                    "name": jobs.module(),
                    "config": jobs.config().cloned().unwrap_or_else(|| json!({})),
                }));
            }
            serde_json::Value::Array(rows)
        };
        if restart_read {
            for name in ["package.json", "profile.yml", "cordis.patch.yml"] {
                assert!(
                    profile_dir.join(name).is_file(),
                    "T073 persisted profile is missing {name}"
                );
            }
        } else {
            fs::write(
                profile_dir.join("package.json"),
                b"{\"name\":\"t071-profile\",\"private\":true,\"dsh\":{\"profile\":{\"bundles\":[]}}}\n",
            )
            .expect("T071 stage profile: write manifest");
            fs::write(
                profile_dir.join("cordis.patch.yml"),
                serde_json::to_vec_pretty(&if verify_settings_mutate {
                    json!([{ "insert": profile_rows.clone() }])
                } else {
                    json!([])
                })
                .expect("Settings profile patch JSON"),
            )
            .expect("T071 stage profile: write patch");
            fs::write(
                profile_dir.join("profile.yml"),
                serde_json::to_vec_pretty(&profile_rows).expect("T072 root composition JSON"),
            )
            .expect("T072 stage profile: write root composition");
        }
        environment.insert(
            "profileContext".to_owned(),
            json!({
                "name": "t071",
                "dir": profile_dir,
                "patchPath": profile_dir.join("cordis.patch.yml"),
                "installAnchor": upstream.join("package.json"),
                "cwd": runtime.path(),
                "home": runtime.path(),
                "startedBundles": [],
                "overlays": [],
                "telemetryDisabledEnv": false,
            }),
        );
    }
