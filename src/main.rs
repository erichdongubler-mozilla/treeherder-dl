use std::{
    cmp::Ordering,
    collections::{BTreeMap, HashSet},
    fs,
    num::NonZeroU8,
    path::PathBuf,
    process::ExitCode,
    str::FromStr,
    sync::Arc,
};

use anyhow::Context as _;
use bytes::Bytes;
use clap::Parser;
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
    #[clap(flatten)]
    options: Options,
    /// Refs. to the revision at the tip of TreeHerder push(es), of the form
    /// `[<project>:]<hash>`. `<project>` defaults to `try`.
    #[clap(value_parser = RevisionRef::from_str)]
    revisions: Vec<RevisionRef>,
}

#[derive(Debug, Parser)]
struct Options {
    #[clap(long)]
    out_dir: PathBuf,
    #[clap(long = "job-type-re")]
    job_type_name_regex: Option<Regex>,
    #[clap(long = "artifact")]
    artifact_names: Vec<String>,
    /// Maximum simultaneous artifact downloads across all revisions. The same
    /// limit applies separately to concurrent revision lookups.
    #[clap(long = "max-parallel", default_value = "10")]
    max_parallel_artifact_downloads: NonZeroU8,
    #[clap(long, default_value = "https://treeherder.mozilla.org")]
    treeherder_host: Url,
    #[clap(long, default_value = "https://firefox-ci-tc.services.mozilla.com")]
    taskcluster_host: Url,
    #[clap(short, long)]
    dry_run: bool,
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

    let Cli { options, revisions } = Cli::parse();

    static APP_USER_AGENT: &str = concat!(env!("CARGO_PKG_NAME"), "/", env!("CARGO_PKG_VERSION"));

    let client = Client::builder()
        .gzip(true)
        .user_agent(APP_USER_AGENT)
        .build()
        .unwrap();

    get_artifacts(&client, &options, &revisions).await
}

struct AlreadyReportedToCommandLine;

async fn get_jobs_for_revision(
    client: &Client,
    options: &Options,
    revision: &RevisionRef,
    progress_bar: &ProgressBar,
) -> Result<Vec<Job>, AlreadyReportedToCommandLine> {
    let Options {
        job_type_name_regex,
        treeherder_host,
        ..
    } = options;
    let RevisionRef {
        project: project_name,
        hash: revision,
    } = revision;

    // Other revisions may already be downloading while this lookup logs.
    macro_rules! report {
        ($level:ident, $($args:tt)*) => {
            if log::log_enabled!(log::Level::$level) {
                let write = || log::log!(log::Level::$level, $($args)*);
                if progress_bar.length() == Some(0) {
                    write();
                } else {
                    progress_bar.suspend(write);
                }
            }
        };
    }

    report!(Info, "fetching revision `{project_name}:{revision}`");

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
                report!(Error, "failed to `GET` `{revision_url}`: {e:?}");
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
            report!(Error, "{e:?}");
            return Err(AlreadyReportedToCommandLine);
        }
    };

    assert!(results.len() == usize::try_from(count).unwrap());
    if count > 1 {
        report!(
            Warn,
            "more than one `result` found for `{project_name}:{revision}`"
        );
    } else if count == 0 {
        report!(
            Error,
            "no `results` found for `{project_name}:{revision}`. Does this push exist?"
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
                report!(Error, "{e:?}");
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
                report!(Error, "{e:?}");
                return Err(AlreadyReportedToCommandLine);
            }
        };

        let expected_count = *expected_all_jobs_count.get_or_insert(all_jobs_count);
        jobs.extend(page_jobs);
        page_count += 1;
        report!(
            Debug,
            "fetched page {page_count} of jobs for push {push_id} ({}/{expected_count} so far)",
            jobs.len()
        );

        next_url = next;
    }

    // NOTE: Jobs can be created while we page. Emit a diagnostic, just in case it helps.
    if let Some(expected_count) = expected_all_jobs_count {
        let actual_count = u32::try_from(jobs.len()).unwrap();
        if actual_count != expected_count {
            report!(
                Warn,
                "expected {expected_count} job(s) for push {push_id} from `{treeherder_host}api/jobs/`, \
                but collected {actual_count} across {page_count} page(s)"
            );
        }
    }
    report!(
        Info,
        "found {} job(s) in push {push_id} for `{project_name}:{revision}`",
        jobs.len()
    );

    if let Some(job_type_name_regex) = job_type_name_regex {
        jobs.retain(|job| job_type_name_regex.is_match(&job.job_type_name));
    }

    if jobs.is_empty() {
        report!(Warn, "no jobs selected for push {push_id}");
        return Ok(jobs);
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
        report!(Debug, "summarized job tree: {summarized_job_tree:#?}");
        report!(
            Info,
            "selected {} jobs across {} platform/option combos for push {push_id}",
            jobs.len(),
            jobs.iter()
                .map(|job| (&job.platform, &job.platform_option))
                .collect::<HashSet<_>>()
                .len(),
        );
    }

    Ok(jobs)
}

async fn get_artifacts(client: &Client, options: &Options, revisions: &[RevisionRef]) -> ExitCode {
    let Options {
        out_dir,
        artifact_names,
        max_parallel_artifact_downloads,
        taskcluster_host,
        dry_run,
        ..
    } = options;
    let max_parallel = usize::from(max_parallel_artifact_downloads.get());
    let progress_bar = &ProgressBar::new(0);
    let mut exit_code = ExitCode::SUCCESS;
    let mut selected_any_jobs = false;

    // Repeated inputs could otherwise race to write the same files.
    let mut seen = HashSet::new();
    let revisions = revisions
        .iter()
        .filter(|rev| seen.insert((&rev.project, &rev.hash)));

    // A ready revision can start downloading while others are still fetching
    // their job lists. Interleave the lists before applying the download limit.
    let artifacts = tokio_stream::iter(revisions)
        .map(|rev| async move {
            (
                &rev.hash,
                get_jobs_for_revision(client, options, rev, progress_bar).await,
            )
        })
        .buffer_unordered(max_parallel)
        .flat_map_unordered(max_parallel, |(revision, result)| {
            let jobs = result.unwrap_or_else(|AlreadyReportedToCommandLine| {
                exit_code = ExitCode::FAILURE;
                Vec::new()
            });
            selected_any_jobs |= !jobs.is_empty();
            let artifacts_len = u64::try_from(jobs.len())
                .expect("number of jobs exceeds `u64::MAX` (!?)")
                .checked_mul(
                    artifact_names
                        .len()
                        .try_into()
                        .expect("number of artifacts exceeds `u64::MAX` (!?)"),
                )
                .expect("number of job-artifact combos exceeds `u64::MAX` (!?)");
            if artifacts_len > 0 {
                progress_bar.inc_length(artifacts_len);
            }

            tokio_stream::iter(jobs.into_iter().flat_map(move |job| {
                let job = Arc::new(job);
                artifact_names
                    .iter()
                    .map(move |name| (revision, Arc::clone(&job), name))
            }))
        });

    let artifacts = artifacts.map(|(revision, job, artifact_name)| {
        async move {
            let job = job.as_ref();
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
    artifacts
        .buffer_unordered(max_parallel)
        .for_each(|()| async { progress_bar.inc(1) })
        .await;
    progress_bar.finish_and_clear();
    if *dry_run && selected_any_jobs {
        log::warn!("no action performed, because `--dry-run` was specified");
    }

    exit_code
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
