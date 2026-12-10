// The preview stores one Blob in IndexedDB to avoid a base64 copy and storage quotas in localStorage.
export async function previewBackground(save?: File | null): Promise<File | undefined> {
  const database = await new Promise<IDBDatabase>((resolve, reject) => {
    const request = indexedDB.open('lion-appearance', 1);
    request.onupgradeneeded = () => { request.result.createObjectStore('background'); };
    request.onerror = () => reject(request.error);
    request.onsuccess = () => resolve(request.result);
  });
  try {
    return await new Promise((resolve, reject) => {
      const transaction = database.transaction('background', save === undefined ? 'readonly' : 'readwrite');
      const store = transaction.objectStore('background');
      const request = save === undefined ? store.get('image')
        : save === null ? store.delete('image')
        : store.put(save, 'image');
      transaction.oncomplete = () => resolve(save === undefined ? request.result : undefined);
      transaction.onabort = () => reject(transaction.error);
    });
  } finally {
    database.close();
  }
}
