import { createFileRoute, notFound } from "@tanstack/react-router";
import { LessonPage } from "../components/Learn";
import { lessonBySlug } from "../lib/lessons";
import { OG_IMAGE, SITE_NAME, SITE_URL } from "../lib/seo";

export const Route = createFileRoute("/learn/$slug")({
  loader: ({ params }) => {
    if (!lessonBySlug(params.slug)) throw notFound();
    return null;
  },
  head: ({ params }) => {
    const lesson = lessonBySlug(params.slug);
    if (!lesson) return {};
    const title = `${lesson.title}: learn OQL — ${SITE_NAME}`;
    const url = `${SITE_URL}/learn/${lesson.slug}`;
    return {
      meta: [
        { title },
        { name: "description", content: lesson.blurb },
        { name: "robots", content: "index, follow, max-image-preview:large, max-snippet:-1" },
        { property: "og:type", content: "article" },
        { property: "og:site_name", content: SITE_NAME },
        { property: "og:url", content: url },
        { property: "og:title", content: title },
        { property: "og:description", content: lesson.blurb },
        { property: "og:image", content: OG_IMAGE.url },
        { name: "twitter:card", content: "summary_large_image" },
        { name: "twitter:title", content: title },
        { name: "twitter:description", content: lesson.blurb },
        { name: "twitter:image", content: OG_IMAGE.url },
      ],
      links: [{ rel: "canonical", href: url }],
    };
  },
  component: Lesson,
});

function Lesson() {
  const { slug } = Route.useParams();
  const lesson = lessonBySlug(slug)!;
  // A new lesson is a new page: its state starts over.
  return <LessonPage key={lesson.slug} lesson={lesson} />;
}
