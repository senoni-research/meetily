import React, { useState, useEffect } from "react";
import { invoke } from '@tauri-apps/api/core';
import { getVersion } from '@tauri-apps/api/app';
import Image from 'next/image';
import AnalyticsConsentSwitch from "./AnalyticsConsentSwitch";
import { Button } from './ui/button';

const NOTE_TAKER = 'https://github.com/senoni-research/note-taker';
const MEETILY_FORK = 'https://github.com/senoni-research/meetily';

export function About() {
    const [currentVersion, setCurrentVersion] = useState<string>('0.1.0');

    useEffect(() => {
        getVersion().then(setCurrentVersion).catch(console.error);
    }, []);

    const open = async (url: string) => {
        try {
            await invoke('open_external_url', { url });
        } catch (error) {
            console.error('Failed to open link:', error);
        }
    };

    return (
        <div className="p-4 space-y-4 h-[80vh] overflow-y-auto">
            <div className="text-center">
                <div className="mb-3">
                    <Image
                        src="icon_128x128.png"
                        alt="Senoni Meetily"
                        width={64}
                        height={64}
                        className="mx-auto"
                    />
                </div>
                <span className="text-sm text-gray-500">Senoni memory-only · v{currentVersion}</span>
                <p className="text-medium text-gray-600 mt-1">
                    Live transcript and notes. Meeting audio stays in RAM and is never written to disk.
                </p>
                <div className="mt-3 flex justify-center gap-2">
                    <Button
                        onClick={() => open(MEETILY_FORK)}
                        variant="outline"
                        size="sm"
                        className="text-xs"
                    >
                        GitHub
                    </Button>
                    <Button
                        onClick={() => open(NOTE_TAKER)}
                        variant="outline"
                        size="sm"
                        className="text-xs"
                    >
                        Architecture (note-taker)
                    </Button>
                </div>
            </div>

            <div className="space-y-3">
                <h2 className="text-base font-semibold text-gray-800">What this build does</h2>
                <div className="grid grid-cols-2 gap-2">
                    <div className="bg-gray-50 rounded p-3">
                        <h3 className="font-bold text-sm text-gray-900 mb-1">System audio</h3>
                        <p className="text-xs text-gray-600 leading-relaxed">Captures microphone and playback so both sides of a call can be transcribed.</p>
                    </div>
                    <div className="bg-gray-50 rounded p-3">
                        <h3 className="font-bold text-sm text-gray-900 mb-1">No audio files</h3>
                        <p className="text-xs text-gray-600 leading-relaxed">Live PCM is discarded after ASR. Save-recording cannot be turned back on.</p>
                    </div>
                    <div className="bg-gray-50 rounded p-3">
                        <h3 className="font-bold text-sm text-gray-900 mb-1">Local ASR and notes</h3>
                        <p className="text-xs text-gray-600 leading-relaxed">WhisperLiveKit and Ollama on loopback. Nothing is sent to Zackriya or a cloud STT.</p>
                    </div>
                    <div className="bg-gray-50 rounded p-3">
                        <h3 className="font-bold text-sm text-gray-900 mb-1">Derived from Meetily</h3>
                        <p className="text-xs text-gray-600 leading-relaxed">MIT fork of Zackriya-Solutions/meetily. Their commercial product is not this app.</p>
                    </div>
                </div>
            </div>

            <div className="pt-2 border-t border-gray-200 text-center">
                <p className="text-xs text-gray-400">
                    Senoni Research · memory-only fork · MIT
                </p>
            </div>
            <AnalyticsConsentSwitch />
        </div>
    );
}
