import { expect, test } from 'bun:test';
import { DEFAULT_PARAKEET_MODEL } from '../../src/constants/modelDefaults';
import { getDefaultTranscriptionModel, type ModelOption } from '../../src/hooks/useTranscriptionModels';
import { PARAKEET_MLX_MODEL, preferredParakeetModel } from '../../src/lib/parakeet';

const whisper: ModelOption = {
  provider: 'whisper', name: 'base.en', displayName: 'Whisper Base', size_mb: 141,
};
const lightning: ModelOption = {
  provider: 'parakeet', name: DEFAULT_PARAKEET_MODEL, displayName: 'Lightning', size_mb: 670,
};

const mlx: ModelOption = {
  provider: 'parakeet', name: PARAKEET_MLX_MODEL, displayName: 'Lightning (MLX)', size_mb: 2470,
};

test('new setups prefer MLX when the packaged backend offers it', () => {
  expect(preferredParakeetModel([lightning, mlx])).toBe(mlx.name);
  expect(preferredParakeetModel([lightning])).toBe(lightning.name);
  expect(preferredParakeetModel([lightning, mlx], lightning.name)).toBe(lightning.name);
  expect(preferredParakeetModel([lightning], mlx.name)).toBe(lightning.name);
});

test('offline import and retranscription honor the selected MLX model', () => {
  const models = [whisper, lightning, mlx];
  expect(getDefaultTranscriptionModel(models, { provider: 'parakeet', model: PARAKEET_MLX_MODEL })).toBe(mlx);
  expect(getDefaultTranscriptionModel(models, { provider: 'localWhisper', model: whisper.name })).toBe(whisper);
});
