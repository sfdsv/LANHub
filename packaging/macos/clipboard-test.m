// Run on a private, unnamed pasteboard. Never read or overwrite the user's copies.
#define LANHUB_TEST_PASTEBOARD
#import "clipboard.m"
#include <assert.h>
int main(void) {
    @autoreleasepool {
        NSPasteboard *board = clipboard();
        unsigned char buf[256];
        size_t n=0;
        const char *text="一行\n二行 🌱";
        long before=hub_change();
        long rev=hub_write(1,text,strlen(text));
        assert(rev > before);
        assert(hub_read(before,3,buf,sizeof buf,&n)==0);
        assert(hub_read(rev,2,buf,sizeof buf,&n)==0);
        assert(hub_read(rev,1,buf,1,&n)==0);
        assert(hub_read(rev,1,buf,sizeof buf,&n)==1 && n==strlen(text) && !memcmp(text,buf,n));
        NSData *png=[[NSData alloc] initWithBase64EncodedString:@"iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mNk+A8AAQUBAScY42YAAAAASUVORK5CYII=" options:0];
        rev=hub_write(2,png.bytes,png.length);
        assert(hub_read(rev,2,buf,sizeof buf,&n)==2 && n==png.length && !memcmp(png.bytes,buf,n));
        [board clearContents];
        [board setString:@"private" forType:NSPasteboardTypeString];
        [board setString:@"" forType:@"org.nspasteboard.ConcealedType"];
        assert(hub_read(hub_change(),3,buf,sizeof buf,&n)==0);
        [board releaseGlobally];
        puts("Private pasteboard tests passed");
    }
}
