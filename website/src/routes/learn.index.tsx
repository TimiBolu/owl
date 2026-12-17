import { createFileRoute } from "@tanstack/react-router";
import { LearnIndex } from "../components/Learn";
import { LEARN_DESCRIPTION, LEARN_TITLE, OG_IMAGE, SITE_NAME, SITE_URL } from "../lib/seo";

export const Route = createFileRoute("/learn/")({
  head: () => ({
    meta: [
      { title: LEARN_TITLE },
      { name: "description", content: LEARN_DESCRIPTION },
      { name: "robots", content: "index, follow, max-image-preview:large, max-snippet:-1" },
      { property: "og:type", content: "website" },
      { property: "og:site_name", content: SITE_NAME },
      { property: "og:locale", content: "en_US" },
      { property: "og:url", content: `${SITE_URL}/learn` },
      { property: "og:title", content: LEARN_TITLE },
      { property: "og:description", content: LEARN_DESCRIPTION },
      { property: "og:image", content: OG_IMAGE.url },
      { name: "twitter:card", content: "summary_large_image" },
      { name: "twitter:title", content: LEARN_TITLE },
      { name: "twitter:description", content: LEARN_DESCRIPTION },
      { name: "twitter:image", content: OG_IMAGE.url },
    ],
    links: [{ rel: "canonical", href: `${SITE_URL}/learn` }],
  }),
  component: LearnIndex,
});
