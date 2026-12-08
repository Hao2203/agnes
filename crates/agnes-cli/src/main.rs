use agnes_agent::{AgentBuilder, History, Prompt, ProviderConfig};
use agnes_tool as tools;

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let mut agent = AgentBuilder::default()
        .with_provider(ProviderConfig::from_env()?)
        .with_tools([tools::Read])
        .with_history(History::default())
        .max_output(2000)
        .with_system_prompt(Prompt::try_from("你是一个智能助手")?)
        .build()?;

    let result = agent.run_turn(Prompt::try_from("你好")?).await?;
    println!("{result}");
    Ok(())
}
