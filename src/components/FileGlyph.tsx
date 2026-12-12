const categories = [
  { extensions: ["png","jpg","jpeg","webp","gif","svg"], color: "#9b79ed", mark: "M6 16l4-5 3 4 2-2 3 3M15 10h.2" },
  { extensions: ["csv","xls","xlsx","ods"], color: "#32b28a", mark: "M8 11h8v6H8zM12 11v6M8 14h8" },
  { extensions: ["pdf","ppt","pptx"], color: "#eb7166", mark: "M8 12h8M8 15h5" },
  { extensions: ["zip","rar","7z","gz","tar"], color: "#d99c30", mark: "M11 4v2m1 2v1m-1 2v1m0 2h2v3h-2z" },
];

export function FileGlyph({ path }: { path: string }) {
  const extension = path.split(".").pop()?.toLowerCase() ?? "";
  const category = categories.find(c => c.extensions.includes(extension));
  return <svg className="file-glyph" aria-hidden="true" viewBox="0 0 24 24" fill={category?.color ?? "#5796e6"}>
    <path d="M4 4q0-2 2-2h8l6 6v12q0 2-2 2H6q-2 0-2-2Z"/>
    <path fill="#ffffff80" d="M14 2v4q0 2 2 2h4Z"/>
    <path fill="none" stroke="white" strokeWidth="1.5" strokeLinecap="round" d={category?.mark ?? "M8 11h8M8 14h8M8 17h5"}/>
  </svg>;
}
