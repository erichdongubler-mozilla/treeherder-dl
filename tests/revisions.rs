use std::{fs, path::Path, time::Duration};

use tokio::{
    io::{AsyncBufReadExt, AsyncWriteExt, BufReader},
    net::{TcpListener, TcpStream},
    process::Command,
    time::timeout,
};

async fn request(server: &TcpListener, expected: &str) -> TcpStream {
    let (socket, _) = server.accept().await.unwrap();
    let mut reader = BufReader::new(socket);
    let mut line = String::new();
    reader.read_line(&mut line).await.unwrap();
    assert!(line.starts_with(expected), "unexpected request: {line}");
    while line != "\r\n" {
        line.clear();
        assert_ne!(reader.read_line(&mut line).await.unwrap(), 0);
    }
    reader.into_inner()
}

async fn respond(mut socket: TcpStream, body: &str) {
    let response = format!(
        "HTTP/1.1 200 OK\r\nConnection: close\r\nContent-Length: {}\r\n\r\n{body}",
        body.len()
    );
    socket.write_all(response.as_bytes()).await.unwrap();
}

#[tokio::test]
async fn revisions_share_the_download_queue() {
    let server = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let host = format!("http://{}", server.local_addr().unwrap());
    let out =
        Path::new(env!("CARGO_TARGET_TMPDIR")).join(format!("revisions-{}", std::process::id()));
    fs::create_dir(&out).unwrap();
    let mut child = Command::new(env!("CARGO_BIN_EXE_treeherder-dl"))
        .env("NO_PROXY", "*")
        .env("RUST_LOG", "error")
        .args(["--treeherder-host", &host, "--taskcluster-host", &host])
        .arg("--out-dir")
        .arg(&out)
        .args(["--artifact", "log", "--max-parallel", "2"])
        .args(["a".repeat(40), "b".repeat(40)])
        .kill_on_drop(true)
        .spawn()
        .unwrap();

    // Neither lookup should wait for the other. Hold one response until the
    // other revision has started downloading, then overlap the two downloads.
    let exercise = async {
        let first = request(&server, "GET /api/project/try/push/").await;
        let second = request(&server, "GET /api/project/try/push/").await;
        let mut downloads = Vec::new();
        for push in [first, second] {
            respond(push, r#"{"meta":{"count":1},"results":[{"id":1}]}"#).await;
            let jobs = request(&server, "GET /api/jobs/?push_id=1").await;
            let page = r#"{
                "count": 1,
                "job_property_names": ["id", "job_group_symbol", "job_type_name", "job_type_symbol",
                    "platform", "result", "state", "task_id", "retry_id", "platform_option"],
                "results": [[1, "G", "test", "T", "linux", "success", "completed", "task", 0, "opt"]]
            }"#;
            respond(jobs, page).await;
            downloads
                .push(request(&server, "GET /api/queue/v1/task/task/runs/0/artifacts/log").await);
        }
        for socket in downloads {
            respond(socket, "test log").await;
        }
        assert!(child.wait().await.unwrap().success());
    };
    timeout(Duration::from_secs(10), exercise)
        .await
        .expect("revisions stalled waiting for one another");

    for hash in ["a".repeat(40), "b".repeat(40)] {
        let file = out.join(hash).join("linux/opt/G/T/task/0/log");
        assert_eq!(fs::read_to_string(file).unwrap(), "test log");
    }
    fs::remove_dir_all(out).unwrap();
}
