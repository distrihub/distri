import { useState } from 'react';
import { DistriProvider } from '@distri/react';
import { Desk } from './Desk';
import { deskTools } from './tools';

const baseUrl = String(import.meta.env.VITE_DISTRI_API_URL ?? 'https://api.distri.dev').replace(/\/+$/, '');
const KEY = 'northwind-help:distri';

interface Session {
  token: string;
  workspaceId: string;
}

/**
 * The desk signs its support agent in to distri.
 *
 * WARNING: local trial only. A real desk never asks for a distri API key: its own server signs
 * the person in and hands this browser a short-lived token (or an end-user token) for them.
 * Here a member of Support pastes a key, kept in this tab only (sessionStorage), never in a
 * file; use the member key with the fewest permissions, never an owner's or admin's.
 */
export function App() {
  const [lookupsOn, setLookupsOn] = useState(true);
  const [session, setSession] = useState<Session | null>(() => {
    const saved = sessionStorage.getItem(KEY);
    return saved ? (JSON.parse(saved) as Session) : null;
  });
  if (!session) {
    return (
      <SignIn
        onDone={(s) => {
          sessionStorage.setItem(KEY, JSON.stringify(s));
          setSession(s);
        }}
      />
    );
  }
  return (
    <DistriProvider
      config={{ baseUrl, apiVersion: 'v1', accessToken: session.token, workspaceId: session.workspaceId }}
      tools={deskTools}
      serveBackgroundCalls={lookupsOn}
    >
      <Desk
        lookupsOn={lookupsOn}
        onLookupsOn={setLookupsOn}
        onSignOut={() => {
          sessionStorage.removeItem(KEY);
          setSession(null);
        }}
      />
    </DistriProvider>
  );
}

function SignIn({ onDone }: { onDone: (s: Session) => void }) {
  const [token, setToken] = useState('');
  const [workspaceId, setWorkspaceId] = useState('');
  return (
    <form
      className="signin"
      onSubmit={(e) => {
        e.preventDefault();
        if (token.trim() && workspaceId.trim()) onDone({ token: token.trim(), workspaceId: workspaceId.trim() });
      }}
    >
      <h1>Northwind Help</h1>
      <p className="dim">Sign in to distri as a member of Support. The key stays in this tab.</p>
      <p className="warn small">
        Local trial only: a real desk gets a short-lived token for its signed-in person from its own server and
        never asks for a key. Use the member key with the fewest permissions, never an owner's or admin's.
      </p>
      <label>
        Workspace id
        <input value={workspaceId} onChange={(e) => setWorkspaceId(e.target.value)} placeholder="the id in distri's settings" />
      </label>
      <label>
        distri key
        <input type="password" value={token} onChange={(e) => setToken(e.target.value)} placeholder="a member's API key" autoComplete="off" />
      </label>
      <button type="submit">Open the desk</button>
      <p className="dim small">distri at {baseUrl}</p>
    </form>
  );
}
