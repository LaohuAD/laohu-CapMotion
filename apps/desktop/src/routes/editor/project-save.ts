// Keep the native revision outside the undoable editor store. A save receipt
// must not itself trigger another edit, nor be reverted by undo/redo.
export function createProjectSave(
	initialRevision: number,
	persist: (revision: number) => Promise<number>,
) {
	let revision = initialRevision;
	let pending = false;
	let saving: Promise<number> | undefined;

	const flush = (force = false): Promise<number> => {
		if (saving) return saving;
		if (!pending && !force) return Promise.resolve(revision);

		saving = Promise.resolve().then(async () => {
			try {
				do {
					pending = false;
					revision = await persist(revision);
				} while (pending);
				return revision;
			} catch (error) {
				// The disk watcher must not auto-apply over an unsaved edit.
				pending = true;
				throw error;
			} finally {
				saving = undefined;
			}
		});
		return saving;
	};

	return {
		flush,
		markChanged() {
			pending = true;
		},
		acceptExternal(next: number) {
			if (saving) throw new Error("Cannot reload while saving");
			revision = next;
			pending = false;
		},
		get revision() {
			return revision;
		},
		get pending() {
			return pending;
		},
		get saving() {
			return !!saving;
		},
	};
}

export function projectSaveError(
	error: unknown,
	text: (value: string) => string,
) {
	const message = error instanceof Error ? error.message : String(error);
	return message.includes("project revision conflict")
		? text(
				"The project changed elsewhere. Check your unsaved edits before loading the external update.",
			)
		: message;
}
