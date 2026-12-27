use std::{
    cmp::Ordering,
    collections::{BTreeMap, HashSet},
    fs,
    num::NonZeroU8,
    path::PathBuf,
    process::ExitCode,
    str::FromStr,
};

use anyhow::Context as _;
use bytes::Bytes;
use clap::{CommandFactory as _, FromArgMatches as _, Parser};
use futures::stream::StreamExt;
use indicatif::ProgressBar;
use joinery::JoinableIterator as _;
use lazy_format::lazy_format;
use regex::Regex;
use reqwest::{Client, StatusCode, Url};
use serde::Deserialize;
use serde_json::Value;

#[derive(Debug, Deserialize)]
struct Revision {
    meta: RevisionMeta,
    results: Vec<RevisionResult>,
}

#[derive(Debug, Deserialize)]
struct RevisionMeta {
    count: u32,
}

#[derive(Debug, Deserialize)]
struct RevisionResult {
    id: u32,
}

/// A single page of the paginated `api/jobs/` endpoint.
#[derive(Debug)]
struct JobsPage {
    /// The number of jobs in the push as a whole, _not_ in this page.
    all_jobs_count: u32,
    /// `Some(…)` if the server has further pages for us to fetch.
    next: Option<String>,
    jobs: Vec<Job>,
}

impl<'de> serde::de::Deserialize<'de> for JobsPage {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::de::Deserializer<'de>,
    {
        #[derive(Debug, Deserialize)]
        struct JobsArena {
            count: u32,
            next: Option<String>,
            job_property_names: Vec<String>,
            results: Vec<Vec<Value>>,
        }

        let JobsArena {
            count: all_jobs_count,
            next,
            job_property_names,
            results,
        } = Deserialize::deserialize(deserializer)?;

        assert!(results
            .iter()
            .all(|res| res.len() == job_property_names.len()));

        macro_rules! assemble_jobs_from_properties {
            (
                $($prop:ident),*
                $(,)?
            ) => {
                struct PropIndices {
                    $($prop: usize,)*
                }
                let indices = PropIndices {
                    $(
                        $prop: job_property_names
                            .iter()
                            .position(|name| name == stringify!($prop))
                            .expect(concat!(
                                "failed to extract field `",
                                stringify!($prop),
                                "`"
                            )),
                    )*
                };

                #[allow(unused_assignments)]
                let jobs = results.into_iter().map(|result| {
                    let mut prop_vals = result.into_iter();
                    let mut iter_idx = 0usize;
                    $(
                        let prop_val =
                            prop_vals.nth(indices.$prop - iter_idx).expect(concat!(
                                "failed to get field `",
                                stringify!($prop),
                                "` from value"
                            ));
                        let $prop = ::serde_json::from_value(prop_val).expect(concat!(
                            "failed to deserialize field `",
                            stringify!($prop),
                            "`"
                        ));
                        iter_idx = indices.$prop.checked_add(1).unwrap();
                    )*
                    Job {
                        $($prop,)*
                    }
                }).collect::<Vec<_>>();

                Ok(JobsPage { all_jobs_count, next, jobs })
                // OPT: Optimal way to do this is likely to identify the next `nth` offset
            };
        }
        assemble_jobs_from_properties! {
            id,
            job_group_symbol,
            job_type_name,
            job_type_symbol,
            platform,
            result,
            state,
            task_id,
            retry_id,
            platform_option,
        }
    }
}

#[derive(Debug, Deserialize)]
struct Job {
    id: u32,
    job_group_symbol: String,
    job_type_name: String,
    job_type_symbol: String,
    platform: String,
    result: String,
    state: String,
    task_id: String,
    platform_option: String,
    /// The Taskcluster run index this job corresponds to; a task that has been retried has
    /// several jobs, distinguished only by this field.
    retry_id: u32,
}

const EXAMPLES: &str = r#"Examples:

  # Download the backing log for every job in a `try` push (project omitted).
  treeherder-dl --out-dir ./artifacts \
    --artifact public/logs/live_backing.log \
    1b2e3c4d5f60718293a4b5c6d7e8f90123456789

  # Same, but for a push on `autoland`, and only WPT jobs.
  treeherder-dl --out-dir ./artifacts \
    --job-type-re 'web-platform-tests' \
    --artifact public/test_info/wptreport.json \
    autoland:96d0d3eb9f85dd16ed1b56a20f010160f95138ac

  # Reuse the WPT options, overriding the output directory for this run.
  # wpt.json: {"out-dir":"./artifacts","job-type-re":"web-platform-tests","artifact":["public/test_info/wptreport.json"]}
  treeherder-dl --preset wpt.json --out-dir ./reports \
    autoland:96d0d3eb9f85dd16ed1b56a20f010160f95138ac

  # Several pushes at once, mixing projects; preview without downloading.
  treeherder-dl --out-dir ./artifacts --dry-run \
    --artifact public/logs/live_backing.log \
    1b2e3c4d5f60718293a4b5c6d7e8f90123456789 \
    autoland:96d0d3eb9f85dd16ed1b56a20f010160f95138ac"#;

/// Downloads artifacts from a TreeHerder instance\[1\] and places them in a directory with
/// directory structures for ease of navigation.
///
/// By default, Mozilla's corporate instance is the host.
///
/// [1]: https://github.com/mozilla/treeherder
#[derive(Debug, Parser)]
#[clap(about, version, after_long_help = EXAMPLES)]
struct Cli {
    /// Read defaults from a JSON object keyed by long option names without `--`.
    /// Command-line options take precedence, including replacing the entire `artifact` list.
    #[clap(long, value_name = "FILE")]
    preset: Option<PathBuf>,
    #[clap(flatten)]
    options: Options,
    /// Refs. to the revision at the tip of TreeHerder push(es), of the form
    /// `[<project>:]<hash>`. `<project>` defaults to `try`.
    #[clap(value_parser = RevisionRef::from_str)]
    revisions: Vec<RevisionRef>,
}

#[derive(Debug, Parser)]
struct Options {
    /// Output directory. Required unless supplied by the preset.
    #[clap(long)]
    out_dir: PathBuf,
    #[clap(long = "job-type-re")]
    job_type_name_regex: Option<Regex>,
    #[clap(long = "artifact")]
    artifact_names: Vec<String>,
    #[clap(long = "max-parallel", default_value = "10")]
    max_parallel_artifact_downloads: NonZeroU8,
    #[clap(long, default_value = "https://treeherder.mozilla.org")]
    treeherder_host: Url,
    #[clap(long, default_value = "https://firefox-ci-tc.services.mozilla.com")]
    taskcluster_host: Url,
    /// Preview downloads. Use `--dry-run=false` to override a dry-run preset.
    #[clap(short, long, action = clap::ArgAction::Set, num_args = 0..=1,
        require_equals = true, default_missing_value = "true", default_value = "false")]
    dry_run: bool,
}

impl Cli {
    fn parse_with_preset() -> Self {
        // Let clap locate --preset without requiring an output directory until defaults are loaded.
        let command = Self::command().mut_arg("out_dir", |arg| {
            arg.required(false).required_unless_present("preset")
        });
        let mut matches = command.get_matches();
        if let Some(path) = matches.get_one::<PathBuf>("preset") {
            let command = fs::read(path)
                .map_err(anyhow::Error::from)
                .and_then(|data| Self::with_defaults(&data))
                .unwrap_or_else(|e| {
                    Self::command()
                        .error(
                            clap::error::ErrorKind::InvalidValue,
                            format!("{}: {e:#}", path.display()),
                        )
                        .exit()
                });
            matches = command.get_matches();
        }
        Self::from_arg_matches_mut(&mut matches).unwrap_or_else(|e| e.exit())
    }

    fn with_defaults(data: &[u8]) -> anyhow::Result<clap::Command> {
        let defaults: BTreeMap<String, Value> = serde_json::from_slice(data)?;
        let options = Options::command();
        let mut command = Self::command();
        for (name, value) in defaults {
            let arg = options
                .get_arguments()
                .find(|arg| arg.get_long() == Some(&name))
                .with_context(|| format!("unknown preset option `{name}`"))?;
            let values: Vec<String> = match (name.as_str(), value) {
                ("artifact", items @ Value::Array(_)) => serde_json::from_value(items)
                    .context("expected a list of strings for `artifact`")?,
                ("dry-run", Value::Bool(flag)) => vec![flag.to_string()],
                ("max-parallel", Value::Number(n)) => vec![n.to_string()],
                (_, Value::String(s)) => vec![s],
                _ => anyhow::bail!("unexpected value for preset option `{name}`"),
            };
            // Use clap's existing parsers and keep explicit arguments ahead of preset defaults.
            command = command.mut_arg(arg.get_id(), |arg| {
                arg.required(false).default_values(values)
            });
        }
        Ok(command)
    }
}

#[test]
fn preset_defaults_and_overrides() {
    let cmd = Cli::with_defaults(
        br#"{"out-dir":"wpt","artifact":["one","two"],"max-parallel":3,"dry-run":true}"#,
    )
    .unwrap();
    let defaults = cmd.clone().try_get_matches_from(["dl"]).unwrap();
    let opts = Cli::from_arg_matches(&defaults).unwrap().options;
    assert_eq!(opts.out_dir, PathBuf::from("wpt"));
    assert_eq!(opts.artifact_names, ["one", "two"]);
    assert_eq!(opts.max_parallel_artifact_downloads.get(), 3);
    assert!(opts.dry_run);

    let args = [
        "dl",
        "--out-dir=logs",
        "--artifact=three",
        "--dry-run=false",
    ];
    let overrides = cmd.try_get_matches_from(args).unwrap();
    let opts = Cli::from_arg_matches(&overrides).unwrap().options;
    assert_eq!(opts.out_dir, PathBuf::from("logs"));
    assert_eq!(opts.artifact_names, ["three"]);
    assert_eq!(opts.max_parallel_artifact_downloads.get(), 3);
    assert!(!opts.dry_run);
}

#[test]
fn validate_preset_options() {
    assert!(Cli::with_defaults(br#"{"typo":true}"#).is_err());
    for preset in [
        r#"{}"#,
        r#"{"out-dir":"logs","max-parallel":0}"#,
        r#"{"out-dir":"logs","job-type-re":"["}"#,
    ] {
        let command = Cli::with_defaults(preset.as_bytes()).unwrap();
        assert!(command.try_get_matches_from(["dl"]).is_err());
    }
}

#[derive(Clone, Debug)]
struct RevisionRef {
    project: String,
    hash: String,
}

impl FromStr for RevisionRef {
    type Err = &'static str;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        let (project, hash) = s.split_once(':').unwrap_or(("try", s));

        if project.is_empty() {
            return Err("expected project name before `:`, got an empty string");
        }

        if !hash.chars().all(|c| matches!(c, '0'..='9' | 'a'..='f')) {
            return Err("expected all characters to be lowercase ASCII hex digits");
        }

        match hash.len().cmp(&40) {
            Ordering::Equal => (),
            Ordering::Less => {
                return Err("hash is not 40 characters; shorter hashes are not allowed (yet?)")
            }
            Ordering::Greater => return Err("hash is not 40 characters"),
        }

        Ok(Self {
            project: project.to_owned(),
            hash: hash.to_owned(),
        })
    }
}

#[tokio::main]
async fn main() -> ExitCode {
    env_logger::builder()
        .filter_level(log::LevelFilter::Info)
        .parse_default_env()
        .init();

    let Cli {
        options, revisions, ..
    } = Cli::parse_with_preset();

    static APP_USER_AGENT: &str = concat!(env!("CARGO_PKG_NAME"), "/", env!("CARGO_PKG_VERSION"));

    let client = Client::builder()
        .gzip(true)
        .user_agent(APP_USER_AGENT)
        .build()
        .unwrap();

    let mut exit_code = ExitCode::SUCCESS;
    for rev_ref in revisions {
        match get_artifacts_for_revision(&client, &options, &rev_ref).await {
            Ok(()) => (),
            Err(AlreadyReportedToCommandLine) => {
                exit_code = 1.into();
            }
        }
    }
    exit_code
}

struct AlreadyReportedToCommandLine;

async fn get_artifacts_for_revision(
    client: &Client,
    options: &Options,
    revision: &RevisionRef,
) -> Result<(), AlreadyReportedToCommandLine> {
    let Options {
        out_dir,
        job_type_name_regex,
        artifact_names,
        max_parallel_artifact_downloads,
        treeherder_host,
        taskcluster_host,
        dry_run,
    } = options;
    let RevisionRef {
        project: project_name,
        hash: revision,
    } = revision;

    log::info!(
        "fetching revision(s) from `{project_name}`: {:?}",
        [&revision]
    );

    let revision_url =
        format!("{treeherder_host}api/project/{project_name}/push/?revision={revision}");

    let response = {
        match client
            .get(&revision_url)
            .send()
            .await
            .map_err(anyhow::Error::new)
        {
            Ok(ok) => ok,
            Err(e) => {
                log::error!("failed to `GET` `{revision_url}`: {e:?}");
                return Err(AlreadyReportedToCommandLine);
            }
        }
    };

    let Revision {
        meta: RevisionMeta { count },
        mut results,
    } = match response
        .json::<Revision>()
        .await
        .with_context(|| format!("failed to parse response from `GET`ting `{revision_url}`"))
    {
        Ok(ok) => ok,
        Err(e) => {
            log::error!("{e:?}");
            return Err(AlreadyReportedToCommandLine);
        }
    };

    assert!(results.len() == usize::try_from(count).unwrap());
    if count > 1 {
        log::warn!("more than one `result` found for specified push");
    } else if count == 0 {
        log::error!(
            "no `results` found; does the push you specified exist at the specified project?"
        );
        return Err(AlreadyReportedToCommandLine);
    }
    let RevisionResult { id: push_id } = results.pop().unwrap();

    let mut jobs = Vec::new();
    let mut expected_all_jobs_count = None;
    let mut page_count = 0usize;
    let mut next_url = Some(format!("{treeherder_host}api/jobs/?push_id={push_id}"));
    while let Some(push_url) = next_url.take() {
        let response = match client
            .get(&push_url)
            .send()
            .await
            .with_context(|| format!("failed to `GET` `{push_url}`"))
        {
            Ok(ok) => ok,
            Err(e) => {
                log::error!("{e:?}");
                return Err(AlreadyReportedToCommandLine);
            }
        };

        let JobsPage {
            all_jobs_count,
            next,
            jobs: page_jobs,
        } = match response.json::<JobsPage>().await.with_context(|| {
            format!("failed to parse response from `GET`ting job URL `{push_url}`")
        }) {
            Ok(ok) => ok,
            Err(e) => {
                log::error!("{e:?}");
                return Err(AlreadyReportedToCommandLine);
            }
        };

        let expected_count = *expected_all_jobs_count.get_or_insert(all_jobs_count);
        jobs.extend(page_jobs);
        page_count += 1;
        log::debug!(
            "fetched page {page_count} of jobs ({}/{expected_count} so far)",
            jobs.len()
        );

        next_url = next;
    }

    // NOTE: Jobs can be created while we page. Emit a diagnostic, just in case it helps.
    if let Some(expected_count) = expected_all_jobs_count {
        let actual_count = u32::try_from(jobs.len()).unwrap();
        if actual_count != expected_count {
            log::warn!(
                "expected {expected_count} job(s) from `{treeherder_host}api/jobs/`, but \
                collected {actual_count} across {page_count} page(s)"
            );
        }
    }
    log::info!("found {} job(s) in push {push_id}", jobs.len());

    if let Some(job_type_name_regex) = job_type_name_regex {
        jobs.retain(|job| job_type_name_regex.is_match(&job.job_type_name));
    }

    if jobs.is_empty() {
        log::warn!("no jobs selected, exiting");
        return Ok(());
    }

    if log::log_enabled!(log::Level::Info) {
        // OPT: We might not need to do this with only `INFO` enabled.
        #[allow(clippy::unwrap_or_default)]
        let summarized_job_tree = jobs.iter().fold(BTreeMap::new(), |mut acc, job| {
            acc.entry(job.platform.clone())
                .or_insert_with(BTreeMap::new)
                .entry(job.platform_option.clone())
                .or_insert_with(BTreeMap::new)
                .entry(&job.job_group_symbol)
                .or_insert_with(BTreeMap::new)
                .entry(&job.job_type_symbol)
                .or_insert_with(Vec::new)
                .push(&job.result);
            acc
        });
        log::debug!("summarized job tree: {summarized_job_tree:#?}");
        log::info!(
            "selected {} jobs across {} platform/option combos",
            jobs.len(),
            jobs.iter()
                .map(|job| (&job.platform, &job.platform_option))
                .collect::<HashSet<_>>()
                .len(),
        );
    }

    let artifacts_len = u64::try_from(jobs.len())
        .expect("number of jobs exceeds `u64::MAX` (!?)")
        .checked_mul(
            artifact_names
                .len()
                .try_into()
                .expect("number of artifacts exceeds `u64::MAX` (!?)"),
        )
        .expect("number of job-artifact combos exceeds `u64::MAX` (!?)");
    let artifacts = tokio_stream::iter(jobs.iter())
        .flat_map(|job| tokio_stream::iter(artifact_names.iter().map(move |name| (job, name))));

    let progress_bar = ProgressBar::new(artifacts_len);
    progress_bar.tick(); // Force the progress bar to show now, rather than waiting until first
                         // completion of a download.

    let artifacts = artifacts.map(|(job, artifact_name)| {
        let client = &client;
        let out_dir = &out_dir;
        let taskcluster_host = &taskcluster_host;
        let progress_bar = progress_bar.clone();
        async move {
            let Job {
                job_group_symbol,
                job_type_symbol,
                job_type_name,
                platform,
                task_id,
                platform_option,
                id,
                retry_id,
                ..
            } = job;

            let job_display = lazy_format!(
                "job {}, task {} (`{}`, retry ID {})",
                id,
                task_id,
                job_type_name,
                retry_id,
            );

            let is_complete = job.state == "completed";
            if !is_complete {
                if log::log_enabled!(log::Level::Warn) {
                    progress_bar.suspend(|| {
                        log::warn!("skipping incomplete {job_display}");
                    });
                }
                return;
            }

            let skip_log_level = match &*job.result {
                "success" | "testfailed" => {
                    // We might have still hit a timeout, but we expect to still have some
                    // artifacts available.
                    None
                }
                "retry" | "usercancel" => Some(log::Level::Debug),
                "exception" => Some(log::Level::Warn),
                _ => Some(log::Level::Warn),
            };
            if let Some(level) = skip_log_level {
                if log::log_enabled!(level) {
                    progress_bar.suspend(|| {
                        log::log!(level, "skipping `{}` {job_display}", job.result);
                    });
                }
                return;
            }

            let local_artifact_path = {
                let segments: &[&dyn std::fmt::Display] = &[
                    revision,
                    platform,
                    platform_option,
                    job_group_symbol,
                    job_type_symbol,
                    task_id,
                    &retry_id,
                    artifact_name,
                ];
                out_dir.join(segments.iter().join_with('/').to_string())
            };

            if local_artifact_path.is_file() {
                if log::log_enabled!(log::Level::Debug) {
                    progress_bar.suspend(|| {
                        log::debug!(
                            "skipping file that already appears to be downloaded: {}",
                            local_artifact_path.display()
                        );
                    });
                }
                return;
            }

            if *dry_run {
                return;
            }

            let artifact =
                match get_artifact(client, taskcluster_host, task_id, artifact_name, *retry_id)
                    .await
                {
                    Ok(bytes) => bytes,
                    Err(code) => {
                        progress_bar.suspend(|| {
                            log::error!(
                                concat!(
                                    "got unexpected response {} with request for {}, ",
                                    "artifact {:?}; skipping download"
                                ),
                                code,
                                job_display,
                                artifact_name
                            );
                        });
                        return;
                    }
                };

            {
                let parent_dir = local_artifact_path.parent().unwrap();
                fs::create_dir_all(parent_dir)
                    .unwrap_or_else(|e| panic!("failed to create `{}`: {e}", parent_dir.display()));
            }
            fs::write(&local_artifact_path, artifact).unwrap_or_else(|e| {
                panic!(
                    "failed to write artifact `{}`: {e}",
                    local_artifact_path.display()
                )
            });
        }
    });
    let max_parallel_artifact_downloads = usize::from(max_parallel_artifact_downloads.get());
    artifacts
        .buffer_unordered(max_parallel_artifact_downloads)
        .for_each(|()| async { progress_bar.inc(1) })
        .await;
    progress_bar.suspend(|| {
        if *dry_run {
            log::warn!("no action performed, because `--dry-run` was specified")
        }
    });

    Ok(())
}

async fn get_artifact(
    client: &Client,
    taskcluster_host: &Url,
    task_id: &str,
    artifact_name: &str,
    retry_id: u32,
) -> Result<Bytes, StatusCode> {
    let url = format!(
        "{taskcluster_host}api/queue/v1/task/{task_id}/runs/{retry_id}/artifacts/{artifact_name}"
    );

    let request = client.get(url);
    log::debug!("sending request {request:?}");

    let response = request.send().await.unwrap();
    {
        let code = response.status();
        if code == StatusCode::OK {
            Ok(response.bytes().await.unwrap())
        } else {
            Err(code)
        }
    }
}
