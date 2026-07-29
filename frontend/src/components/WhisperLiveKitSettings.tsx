import { useCallback, useEffect, useState } from 'react';
import { invoke } from '@tauri-apps/api/core';
import { Button } from './ui/button';
import { Label } from './ui/label';
import { CheckCircle2, Loader2, XCircle } from 'lucide-react';

interface WhisperLiveKitInfo {
  url: string;
  language: string;
  forcedByEnv: boolean;
}

type CheckState =
  | { status: 'idle' }
  | { status: 'checking' }
  | { status: 'ok'; url: string }
  | { status: 'failed'; message: string };

/**
 * Settings panel for the streaming transcription server.
 *
 * There is no model to choose: transcription runs on a WhisperLiveKit server on
 * loopback, so the panel reports where it will connect and lets the user confirm
 * the server answers before starting a meeting.
 */
export function WhisperLiveKitSettings() {
  const [info, setInfo] = useState<WhisperLiveKitInfo | null>(null);
  const [check, setCheck] = useState<CheckState>({ status: 'idle' });

  useEffect(() => {
    invoke<WhisperLiveKitInfo>('get_whisperlivekit_settings')
      .then(setInfo)
      .catch((error) => console.error('Failed to read WhisperLiveKit settings:', error));
  }, []);

  const runCheck = useCallback(async () => {
    setCheck({ status: 'checking' });
    try {
      const url = await invoke<string>('check_whisperlivekit_server');
      setCheck({ status: 'ok', url });
    } catch (error) {
      setCheck({ status: 'failed', message: String(error) });
    }
  }, []);

  return (
    <div className="mt-6 space-y-3">
      <div>
        <Label className="block text-sm font-medium text-gray-700 mb-1">Transcription server</Label>
        <p className="text-sm text-gray-600">
          Audio is streamed to a WhisperLiveKit server on your machine and is never written to disk.
          Start it with <code className="px-1 bg-gray-100 rounded">./scripts/start_asr.sh</code> before
          recording.
        </p>
      </div>

      <dl className="text-sm text-gray-700 space-y-1">
        <div className="flex gap-2">
          <dt className="text-gray-500 w-20">Address</dt>
          <dd className="font-mono">{info?.url ?? '…'}</dd>
        </div>
        <div className="flex gap-2">
          <dt className="text-gray-500 w-20">Language</dt>
          <dd className="font-mono">{info?.language ?? '…'}</dd>
        </div>
      </dl>

      <p className="text-xs text-gray-500">
        {info?.forcedByEnv
          ? 'Set by MEETILY_ASR_URL, which overrides this setting.'
          : 'Change it by setting MEETILY_ASR_URL or MEETILY_ASR_LANGUAGE before launching.'}
      </p>

      <div className="flex items-center gap-3">
        <Button
          type="button"
          variant="outline"
          size="sm"
          onClick={runCheck}
          disabled={check.status === 'checking'}
        >
          {check.status === 'checking' && <Loader2 className="h-4 w-4 mr-2 animate-spin" />}
          Check server
        </Button>

        {check.status === 'ok' && (
          <span className="flex items-center text-sm text-green-600">
            <CheckCircle2 className="h-4 w-4 mr-1" />
            Ready
          </span>
        )}
        {check.status === 'failed' && (
          <span className="flex items-start text-sm text-red-600">
            <XCircle className="h-4 w-4 mr-1 mt-0.5 shrink-0" />
            {check.message}
          </span>
        )}
      </div>
    </div>
  );
}
