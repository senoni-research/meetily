import { UpdateInfo } from '@/services/updateService';

interface UpdateDialogProps {
  open: boolean;
  onOpenChange: (open: boolean) => void;
  updateInfo: UpdateInfo | null;
}

/** Automatic download/install is disabled in this Senoni build. */
export function UpdateDialog(_props: UpdateDialogProps) {
  return null;
}
