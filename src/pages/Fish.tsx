import AgentPage from '../agent/AgentDev';

/// The Agent now lives in the main shell. The former separate mini-program
/// window, its `agent.html` entry, the old Fish page and settings tab are gone;
/// this route is exactly the conversation column that used to run standalone.
export default function Fish() {
  return <AgentPage />;
}
