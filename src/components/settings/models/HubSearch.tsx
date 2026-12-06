import React, { useRef, useState } from "react";
import { useTranslation } from "react-i18next";
import { ArrowDownToLine, Loader2, Search } from "lucide-react";
import { openUrl } from "@tauri-apps/plugin-opener";
import { commands, type HubModel, type HubRepo } from "@/bindings";
import { Button } from "@/components/ui/Button";
import { CODE_CLASS } from "@/components/shared/modelTable/columns";
import { formatModelSize } from "@/lib/utils/format";
import { useModelStore } from "@/stores/modelStore";
import { notify } from "@/stores/noticeStore";

type Search =
  | { state: "idle" }
  | { state: "searching"; query: string }
  | { state: "found"; query: string; models: HubModel[] }
  | { state: "failed"; query: string; error: string };

type Files =
  | { state: "loading" }
  | { state: "listed"; repo: HubRepo }
  | { state: "failed"; error: string };

const INDENT = "ps-[42px] pe-[12px]";

/** A repository's GGUF files, each added to the model list and downloaded by a press. */
const RepoFiles: React.FC<{ files: Files }> = ({ files }) => {
  const { t } = useTranslation();
  const listed = useModelStore((s) => s.models);
  const [adding, setAdding] = useState<string | null>(null);

  if (files.state === "loading") {
    return (
      <Loader2
        className="my-[6px] size-[14px] animate-spin text-ink-3"
        aria-hidden="true"
      />
    );
  }
  if (files.state === "failed") {
    return (
      <p className="py-[4px] text-small text-ink-2">
        {t("settings.models.hub.filesFailed")}{" "}
        <span className="select-text text-ink-3">{files.error}</span>
      </p>
    );
  }
  const { repo } = files;
  if (!repo.files.length) {
    return (
      <p className="py-[4px] text-small text-ink-2">
        {t("settings.models.hub.noFiles")}
      </p>
    );
  }

  const add = async (filename: string) => {
    setAdding(filename);
    try {
      const result = await commands.addHubModel(
        repo.repo_id,
        repo.revision,
        filename,
      );
      if (result.status !== "ok") {
        notify({
          title: t("settings.models.hub.addFailed", { name: filename }),
          detail: result.error,
        });
        return;
      }
      // The list first, so the download's row is there to show it.
      await useModelStore.getState().loadModels();
      void useModelStore.getState().downloadModel(result.data.id);
    } finally {
      setAdding(null);
    }
  };

  return (
    <ul className="flex flex-col gap-[2px] py-[4px]">
      {repo.files.map((file) => {
        const added = listed.some(
          (m) => m.id === `${repo.repo_id}/${file.filename}`,
        );
        return (
          <li
            key={file.filename}
            className="flex min-h-[28px] items-center gap-[10px] text-small"
          >
            <span className="min-w-0 flex-1 truncate text-text select-text">
              {file.filename}
            </span>
            <span className="shrink-0 tabular-nums text-ink-3">
              {formatModelSize(file.size_bytes / (1024 * 1024))}
            </span>
            {added ? (
              <span className="w-[86px] shrink-0 text-end text-ink-3">
                {t("settings.models.hub.added")}
              </span>
            ) : (
              <Button
                variant="secondary"
                size="sm"
                className="w-[86px] shrink-0"
                disabled={adding !== null}
                onClick={() => void add(file.filename)}
              >
                {adding === file.filename ? (
                  <Loader2
                    className="mx-auto size-[14px] animate-spin"
                    aria-hidden="true"
                  />
                ) : (
                  t("settings.models.hub.download")
                )}
              </Button>
            )}
          </li>
        );
      })}
    </ul>
  );
};

/** One repository of a search: what it is, whether it runs here, and its files. */
const HubRow: React.FC<{ model: HubModel }> = ({ model }) => {
  const { t, i18n } = useTranslation();
  const [files, setFiles] = useState<Files | null>(null);
  const runs = model.fit === "runs" || model.fit === "untested";

  const toggleFiles = async () => {
    if (files) {
      setFiles(null);
      return;
    }
    setFiles({ state: "loading" });
    const result = await commands.getHubModelFiles(model.repo_id);
    setFiles(
      result.status === "ok"
        ? { state: "listed", repo: result.data }
        : { state: "failed", error: result.error },
    );
  };

  const why =
    model.fit === "untested"
      ? t("settings.models.hub.fit.untested")
      : model.fit === "other_architecture"
        ? t("settings.models.hub.fit.otherArchitecture")
        : model.fit === "not_gguf"
          ? t("settings.models.hub.fit.notGguf")
          : null;
  const made = [model.architecture, model.library].filter(Boolean).join(" · ");

  return (
    <li className={`${INDENT} py-[5px]`}>
      <div className="flex items-center gap-[10px]">
        <div className={`min-w-0 flex-1 ${runs ? "" : "opacity-60"}`}>
          <button
            type="button"
            onClick={() =>
              openUrl(`https://huggingface.co/${model.repo_id}`).catch(
                console.error,
              )
            }
            className="max-w-full cursor-pointer truncate text-start text-body text-text underline decoration-line-strong underline-offset-[3px] hover:decoration-text focus:outline-none focus-visible:ring-1 focus-visible:ring-logo-primary"
          >
            {model.repo_id}
          </button>
          <p className="flex items-center gap-[8px] text-small text-ink-3">
            {made && <span className="truncate">{made}</span>}
            <span
              className="flex shrink-0 items-center gap-[3px] tabular-nums"
              title={t("settings.models.hub.downloads")}
            >
              <ArrowDownToLine className="size-[11px]" aria-hidden="true" />
              {new Intl.NumberFormat(i18n.language, {
                notation: "compact",
              }).format(model.downloads)}
            </span>
          </p>
          {why && (
            <p
              className={`text-small ${model.fit === "untested" ? "text-warning" : "text-ink-2"}`}
            >
              {why}
            </p>
          )}
        </div>
        {runs && (
          <Button
            variant="secondary"
            size="sm"
            className="shrink-0"
            aria-expanded={files !== null}
            onClick={() => void toggleFiles()}
          >
            {t(
              files
                ? "settings.models.hub.hideFiles"
                : "settings.models.hub.files",
            )}
          </Button>
        )}
      </div>
      {files && <RepoFiles files={files} />}
    </li>
  );
};

/**
 * Under a search of the Models page: the same search on the Hugging Face Hub,
 * for models the built-in list doesn't have. Asked for by a press, so typing
 * in the search never leaves this computer on its own.
 */
export const HubSearch: React.FC<{ query: string }> = ({ query }) => {
  const { t } = useTranslation();
  const [search, setSearch] = useState<Search>({ state: "idle" });
  // The latest request: an answer to an earlier one is dropped.
  const asked = useRef(0);

  const run = async () => {
    const id = ++asked.current;
    setSearch({ state: "searching", query });
    const result = await commands.searchHubModels(query);
    if (asked.current !== id) return;
    setSearch(
      result.status === "ok"
        ? { state: "found", query, models: result.data }
        : { state: "failed", query, error: result.error },
    );
  };

  // Results stay only while the search still says what they were asked for.
  const shown =
    search.state !== "idle" && search.query === query ? search : null;

  if (!shown || shown.state === "failed") {
    return (
      <div className={`${INDENT} flex flex-col items-start gap-[6px] py-[6px]`}>
        {shown && (
          <p className="text-small text-ink-2">
            {t("settings.models.hub.failed")}{" "}
            <span className="select-text text-ink-3">{shown.error}</span>
          </p>
        )}
        <Button
          variant="secondary"
          size="sm"
          className="flex max-w-full items-center gap-[8px]"
          onClick={() => void run()}
        >
          <Search className="size-[13px] shrink-0" aria-hidden="true" />
          <span className="truncate">
            {t("settings.models.hub.search", { query })}
          </span>
        </Button>
      </div>
    );
  }
  if (shown.state === "searching") {
    return (
      <p
        className={`${INDENT} flex items-center gap-[8px] py-[10px] text-small text-ink-2`}
      >
        <Loader2 className="size-[14px] animate-spin" aria-hidden="true" />
        {t("settings.models.hub.searching")}
      </p>
    );
  }
  return (
    <section>
      <h3 className={`${INDENT} flex h-[28px] items-center ${CODE_CLASS}`}>
        {t("settings.models.hub.title")}
      </h3>
      {shown.models.length ? (
        <ul className="flex flex-col">
          {shown.models.map((model) => (
            <HubRow key={model.repo_id} model={model} />
          ))}
        </ul>
      ) : (
        <p className={`${INDENT} py-[6px] text-small text-ink-2`}>
          {t("settings.models.hub.none", { query })}
        </p>
      )}
    </section>
  );
};
