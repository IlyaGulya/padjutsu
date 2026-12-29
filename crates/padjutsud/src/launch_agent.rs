use lunchctl::LaunchAgent;
use plist::{Dictionary, Value};

pub(super) fn write(agent: &LaunchAgent) -> Result<(), plist::Error> {
    let path = agent.path();
    let previous = if path.exists() {
        plist::from_file(&path)?
    } else {
        Dictionary::new()
    };
    plist::to_file_xml(path, &configuration(agent, previous)?)
}

fn configuration(
    agent: &LaunchAgent,
    mut previous: Dictionary,
) -> Result<Dictionary, plist::Error> {
    let mut config = plist::to_value(agent)?
        .into_dictionary()
        .expect("LaunchAgent serializes as a plist dictionary");
    // SDL's HID reader runs on its own thread, outside our real-time loop.
    // The default launchd daemon policy throttles that reader under load.
    config.insert("ProcessType".into(), Value::from("Interactive"));
    // lunchctl doesn't model the user's backend and metrics overrides.
    if let Some(env) = previous.remove("EnvironmentVariables") {
        config.insert("EnvironmentVariables".into(), env);
    }
    Ok(config)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn interactive_agent_survives_reconfiguration_and_lunchctl_reads() {
        let mut agent = LaunchAgent::new(super::super::APP_LABEL);
        agent.program_arguments = vec!["padjutsud".into(), "run".into()];
        let mut first = configuration(&agent, Dictionary::new()).unwrap();
        assert_eq!(first["ProcessType"].as_string(), Some("Interactive"));

        let mut env = Dictionary::new();
        env.insert("PADJUTSU_MOUSE_BACKEND".into(), "virtual-hid".into());
        first.insert(
            "EnvironmentVariables".into(),
            Value::Dictionary(env.clone()),
        );
        agent.program_arguments.push("--verbose".into());
        let updated = configuration(&agent, first).unwrap();
        assert_eq!(updated["ProcessType"].as_string(), Some("Interactive"));
        assert_eq!(updated["EnvironmentVariables"].as_dictionary(), Some(&env));
        let loaded: LaunchAgent =
            plist::from_value(&Value::Dictionary(updated)).unwrap();
        assert_eq!(loaded.program_arguments, agent.program_arguments);
    }
}
