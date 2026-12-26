/* The part of expat's interface that libdom's XML binding uses.
 * Implemented by miniexpat.c. */
#ifndef MINIEXPAT_H
#define MINIEXPAT_H

typedef char XML_Char;
typedef struct XML_ParserStruct *XML_Parser;
enum XML_Status { XML_STATUS_ERROR = 0, XML_STATUS_OK = 1 };
enum XML_ParamEntityParsing { XML_PARAM_ENTITY_PARSING_NEVER, XML_PARAM_ENTITY_PARSING_UNLESS_STANDALONE, XML_PARAM_ENTITY_PARSING_ALWAYS };

typedef void (*XML_StartElementHandler)(void *, const XML_Char *, const XML_Char **);
typedef void (*XML_EndElementHandler)(void *, const XML_Char *);
typedef void (*XML_PlainHandler)(void *);
typedef void (*XML_CharacterDataHandler)(void *, const XML_Char *, int);
typedef void (*XML_CommentHandler)(void *, const XML_Char *);
typedef void (*XML_StartDoctypeDeclHandler)(void *, const XML_Char *, const XML_Char *, const XML_Char *, int);
typedef int (*XML_ExternalEntityRefHandler)(XML_Parser, const XML_Char *, const XML_Char *, const XML_Char *, const XML_Char *);

XML_Parser XML_ParserCreateNS(const XML_Char *encoding, XML_Char separator);
XML_Parser XML_ExternalEntityParserCreate(XML_Parser, const XML_Char *context, const XML_Char *encoding);
void XML_ParserFree(XML_Parser);
enum XML_Status XML_Parse(XML_Parser, const char *data, int len, int is_final);
void XML_SetUserData(XML_Parser, void *);
void XML_SetElementHandler(XML_Parser, XML_StartElementHandler, XML_EndElementHandler);
void XML_SetCdataSectionHandler(XML_Parser, XML_PlainHandler start, XML_PlainHandler end);
void XML_SetCharacterDataHandler(XML_Parser, XML_CharacterDataHandler);
void XML_SetCommentHandler(XML_Parser, XML_CommentHandler);
void XML_SetStartDoctypeDeclHandler(XML_Parser, XML_StartDoctypeDeclHandler);
void XML_SetDefaultHandlerExpand(XML_Parser, XML_CharacterDataHandler);
void XML_SetExternalEntityRefHandler(XML_Parser, XML_ExternalEntityRefHandler);
int XML_SetParamEntityParsing(XML_Parser, enum XML_ParamEntityParsing);
#endif
