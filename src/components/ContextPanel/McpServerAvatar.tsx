import { useEffect, useMemo, useState } from 'react';
import { getMcpServerIcon } from '../../api/client';
import type { McpServerResponse } from '../../generated/bindings';
import styles from './McpServerAvatar.module.css';

// One request per server and URL for the whole app run, "no icon" included. A
// failed one is forgotten, so the next avatar to mount asks again.
const icons = new Map<string, Promise<string | null>>();

const loadIcon = (id: string, key: string): Promise<string | null> => {
  let icon = icons.get(key);
  if (!icon) {
    icon = getMcpServerIcon(id).catch(() => {
      icons.delete(key);
      return null;
    });
    icons.set(key, icon);
  }
  return icon;
};

const getFallbackLabel = (server?: McpServerResponse | null): string => {
  const transport = server?.transport;
  const command = transport && transport.type === 'stdio' ? transport.command : undefined;
  const source = server?.name || command || 'M';
  const parts = source.trim().split(/\s+/).filter(Boolean);
  if (parts.length >= 2) {
    return `${parts[0]![0]}${parts[1]![0]}`.toUpperCase();
  }
  return source.slice(0, 2).toUpperCase();
};

interface McpServerAvatarProps {
  server?: McpServerResponse | null;
  disabled?: boolean;
}

const McpServerAvatar = ({ server, disabled = false }: McpServerAvatarProps) => {
  const id = server?.id;
  const url = server?.transport?.type === 'http' ? server.transport.url : undefined;
  const fallbackLabel = useMemo(() => getFallbackLabel(server), [server]);
  const key = id && url ? `${id} ${url}` : null;
  const [loaded, setLoaded] = useState<{ key: string; icon: string | null } | null>(null);
  // An icon loaded for an earlier URL is not this server's any more.
  const icon = loaded?.key === key ? loaded?.icon : null;

  useEffect(() => {
    if (!id || !key) return undefined;
    let current = true;
    void loadIcon(id, key).then((loadedIcon) => {
      if (current) setLoaded({ key, icon: loadedIcon });
    });
    return () => {
      current = false;
    };
  }, [id, key]);

  if (icon) {
    return (
      <span className={styles.avatar}>
        <img src={icon} alt="" className={styles.image} onError={() => setLoaded(null)} />
      </span>
    );
  }

  // Hidden from screen readers: the server's name is always next to it.
  return (
    <span aria-hidden="true" className={`${styles.avatar} ${disabled ? styles.fallbackDisabled : ''}`}>
      {fallbackLabel}
    </span>
  );
};

export default McpServerAvatar;
