#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod logging;
#[cfg(windows)]
mod win;

#[cfg(windows)]
fn run_windows() -> anyhow::Result<()> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let mode = args.first().map(String::as_str).unwrap_or("--service");
    let to_file = matches!(mode, "--service" | "--agent");
    logging::init_logging(to_file);

    match mode {
        "--service" => win::service::run_service_dispatcher(),
        "--agent" => {
            let stop_event = args
                .windows(2)
                .find(|pair| pair[0] == "--stop-event")
                .map(|pair| pair[1].as_str());
            win::agent::run_agent(stop_event)
        }
        "install" => {
            let start_after = args.iter().any(|a| a == "--start");
            win::scm::install_service(start_after)
        }
        "uninstall" => win::scm::uninstall_service(),
        "start" => win::scm::start_service(),
        "stop" => win::scm::stop_service(),
        "status" => {
            let status = neardesk_input::query_service_status();
            println!("{}", serde_json::to_string_pretty(&status)?);
            Ok(())
        }
        other => anyhow::bail!(
            "未知参数：{other}\n用法: neardesk-service [--service | --agent [--stop-event <name>] | install [--start] | uninstall | start | stop | status]"
        ),
    }
}

fn main() {
    #[cfg(windows)]
    {
        if let Err(err) = run_windows() {
            tracing::error!(error = %err, "neardesk-service 执行失败");
            eprintln!("neardesk-service error: {err:#}");
            std::process::exit(1);
        }
    }

    #[cfg(not(windows))]
    {
        logging::init_logging(false);
        eprintln!("neardesk-service is only supported on Windows.");
    }
}
