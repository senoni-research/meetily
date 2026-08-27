"use client"

import { AlertCircle } from "lucide-react"

export function BetaSettings() {

  return (
    <div className="space-y-6">
      <div className="flex items-start gap-3 p-4 bg-slate-50 border border-slate-200 rounded-lg">
        <AlertCircle className="h-5 w-5 text-slate-600 flex-shrink-0 mt-0.5" />
        <div className="text-sm text-slate-800">
          <p className="font-medium">Audio import is off</p>
          <p className="mt-1">
            This Senoni build does not import or retranscribe audio files. Transcribe a file with
            senoni-research/note-taker instead.
          </p>
        </div>
      </div>
    </div>
  );
}
