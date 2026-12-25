export const tagToken = (tag: string) => "#" + (/\s/.test(tag) ? '"' + tag.replaceAll('"', "") + '"' : tag);
