// Handle source anchors before the opener plugin's window listener. Leave other
// links (including local document links and in-page footnotes) to their owners.
export function sourceLinkClick(open: (url: string) => Promise<void>, failed: () => void) {
  return (event: MouseEvent): void => {
    if (event.defaultPrevented || event.button !== 0 || !(event.target instanceof window.Element)) return;
    const link = event.target.closest<HTMLAnchorElement>(
      ".detail-sources a.source-link[href], .sources-list a.source-card[href], .answer-citations a[href]",
    );
    if (!link) return;
    event.preventDefault();
    void open(link.getAttribute("href")!).catch(failed);
  };
}
