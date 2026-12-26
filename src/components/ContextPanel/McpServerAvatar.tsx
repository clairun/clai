import { useEffect, useMemo, useState } from 'react';
import { getMcpServerIcon } from '../../api/client';
import type { McpServerResponse } from '../../generated/bindings';
import styles from './McpServerAvatar.module.css';

// One request per server and URL for the whole app run, "no icon" included.
const icons = new Map<string, Promise<string | null>>();

const loadIcon = (id: string, url: string): Promise<string | null> => {
  const key = `${id} ${url}`;
  let icon = icons.get(key);
  if (!icon) {
    icon = getMcpServerIcon(id).catch(() => null);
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
  const [icon, setIcon] = useState<string | null>(null);

  useEffect(() => {
    if (!id || !url) return undefined;
    let current = true;
    void loadIcon(id, url).then((loaded) => {
      if (current) setIcon(loaded);
    });
    return () => {
      current = false;
    };
  }, [id, url]);

  if (url && icon) {
    return (
      <span className={styles.avatar}>
        <img src={icon} alt="" className={styles.image} onError={() => setIcon(null)} />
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
