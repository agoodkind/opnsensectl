use super::*;

fn request(program: &str) -> Request {
    Request {
        program: program.to_owned(),
        args: vec![],
        sudo: false,
        timeout: Duration::from_secs(30),
        stdin: vec![],
    }
}

#[tokio::test]
async fn drain_output_while_writing_stdin_and_close_the_input() -> io::Result<()> {
    let runner = LocalExecutor::default();
    for size in [2279, 219 * 1024] {
        let mut command = request("/bin/cat");
        let data = (0..=255).cycle().take(size).collect::<Vec<u8>>();
        command.stdin = data.clone();
        let response = runner.execute(command).await?;
        assert_eq!(response.code, 0);
        assert_eq!(response.stdout.bytes, data);
        assert!(!response.timed_out);
        assert!(!response.output_incomplete);
    }
    let mut command = request("/usr/bin/printf");
    command.args = ["<%s>", "one two", "a,b", "'quoted'", ""]
        .map(str::to_owned)
        .to_vec();
    let response = runner.execute(command).await?;
    assert_eq!(response.stdout.bytes, b"<one two><a,b><'quoted'><>");
    runner.shutdown().await;
    let err = runner.execute(request("/bin/cat")).await.unwrap_err();
    assert_eq!(err.kind(), io::ErrorKind::Interrupted);
    Ok(())
}

#[test]
fn reject_invalid_arguments_and_self_restart() {
    for name in ["", "null\0byte", &"x".repeat(4097)] {
        let error = request(name).validate().unwrap_err();
        assert!(error.to_string().contains("opnsensectl exec"));
    }
    let mut direct = request("/usr/sbin/service");
    direct.args = vec!["opnsensed".to_owned(), "onerestart".to_owned()];
    assert!(
        direct
            .validate()
            .unwrap_err()
            .to_string()
            .contains("daemon restart")
    );
    direct.args[1] = "status".to_owned();
    assert!(direct.validate().is_ok());
}
