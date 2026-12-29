/* What this crate adds to libdvdcss, whose own files are as upstream released
 * them: its settings, the system's error of a call that failed, and a bound on
 * the search for a title key.
 *
 * SPDX-License-Identifier: GPL-3.0-or-later */
#include "config.h"

#include <errno.h>
#include <string.h>
#ifdef _WIN32
#   include <windows.h>
#endif

#include "libdvdcss.h"

/* Stands in for getenv() in all of libdvdcss (config.h). The library is set up
 * the same wherever it runs, whatever is in the environment, which is neither
 * read nor written: no key goes to a disk, nothing is written to standard
 * error, and keys are taken in the default way. */
char *scryer_dvdcss_setting( const char *name )
{
    static char off[] = "off";
    return strcmp( name, "DVDCSS_CACHE" ) ? NULL : off;
}

static void forget_error( void )
{
    errno = 0;
#ifdef _WIN32
    SetLastError( 0 );
#endif
}

/* The system's error since forget_error(), 0 for none. */
static int last_error( void )
{
#ifdef _WIN32
    return (int)GetLastError();
#else
    return errno;
#endif
}

dvdcss_t scryer_dvdcss_open( const char *target, int *error )
{
    dvdcss_t dvdcss;

    forget_error();
    dvdcss = dvdcss_open( target );
    *error = dvdcss ? 0 : last_error();
    /* The library allocates itself without clearing, and sets no title key
     * until one is taken: a read before that would descramble with whatever
     * the memory held. No key is all zeros, as the library itself has it. */
    if( dvdcss )
        memset( dvdcss->css.p_title_key, 0, sizeof( dvdcss->css.p_title_key ) );
    return dvdcss;
}

int scryer_dvdcss_read( dvdcss_t dvdcss, void *buffer, int blocks, int *error )
{
    int read;

    forget_error();
    read = dvdcss_read( dvdcss, buffer, blocks, DVDCSS_READ_DECRYPT );
    *error = read < 0 ? last_error() : 0;
    return read;
}

/* The search in progress. The caller lets one run at a time. */
static int ( *searched_read )( dvdcss_t, void *, int );
static int search_left;

static int bounded_read( dvdcss_t dvdcss, void *buffer, int blocks )
{
    int read;

    if( search_left < blocks )
        return 0;
    search_left -= blocks;
    read = searched_read( dvdcss, buffer, blocks );
    /* An error is given as the end. The library would close the device and open
     * it again, and go on over a disc that cannot be read. */
    return read < 0 ? 0 : read;
}

/* Seek to a block and take the key of the title there. A drive that does not
 * hand it out makes the library look for it in the title's own sectors, up to
 * 9 GB of them: at most `budget` blocks are read here. */
int scryer_dvdcss_seek_key( dvdcss_t dvdcss, int block, int budget )
{
    int at;

    searched_read = dvdcss->pf_read;
    search_left = budget;
    dvdcss->pf_read = bounded_read;
    at = dvdcss_seek( dvdcss, block, DVDCSS_SEEK_KEY );
    dvdcss->pf_read = searched_read;
    /* A title whose key was not found is not read with the key of the one
     * before it: its scrambled sectors come as they are. */
    if( at < 0 )
        memset( dvdcss->css.p_title_key, 0, sizeof( dvdcss->css.p_title_key ) );
    return at;
}
